//! The `task` library of native builds: the VM's cooperative scheduler
//! (`src/vm/libs/task.rs` there) on this runtime's coroutines.
//!
//! Every task is a coroutine. `task.spawn` runs one right away,
//! `task.defer` queues it for the next scheduler pass, and `task.delay` and
//! `task.wait` park it until a deadline. A native extension parks a task
//! as a *poller* through `api->task_park` (`ui.poll` does, so that
//! `task.spawn(function() ui.run(...) end)` returns at once while the window
//! keeps running): the scheduler then pumps the extension's event loop
//! itself, hands the events to the first poller and wakes the others when
//! their timeout is up.
//!
//! The scheduler runs while the main program blocks in `task.wait`, when an
//! extension asks it to (`api->run_tasks`, which `ui.poll` outside a task
//! does every frame), and once the main chunk has returned
//! ([`__nyk_finish`]), when the program keeps running until no task is left
//! waiting. A task that ends in an error is reported on stderr as
//! `task error: <message>` and the others go on; the program then fails.
//!
//! Blocking native work (`@neyuki/net`, `os.spawn`) runs on the worker pool
//! in `background.rs` while only the calling task suspends, and resumes it on
//! the main thread once done.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::args::{number, table_of};
use crate::{NykVal, Table, background, corolib, fail, is_callable};

type Res = Result<Vec<NykVal>, String>;

/// Called from a worker thread after it queued a completion, to wake a
/// native extension that is blocked in its own event loop.
pub(crate) type Waker = Arc<dyn Fn() + Send + Sync>;

/// Shared completion queue that background workers push into and the
/// scheduler drains on the main thread.
#[derive(Default)]
pub(crate) struct Inbox {
    done: Mutex<VecDeque<background::Completion>>,
    wake: Condvar,
    waker: Mutex<Option<Waker>>,
}

impl Inbox {
    pub(crate) fn push(&self, completion: background::Completion) {
        self.done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(completion);
        self.wake.notify_all();
        let waker = self.waker.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(wake) = waker {
            wake();
        }
    }

    fn set_waker(&self, waker: Waker) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(waker);
    }

    #[cfg(test)]
    fn clear_waker(&self) {
        *self.waker.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn has_waker(&self) -> bool {
        self.waker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }

    fn drain(&self) -> Vec<background::Completion> {
        self.done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain(..)
            .collect()
    }

    fn is_empty(&self) -> bool {
        self.done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_empty()
    }

    fn wait_timeout(&self, wait: Duration) {
        let guard = self.done.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.is_empty() {
            return;
        }
        let _ = self.wake.wait_timeout(guard, wait);
    }
}

/// What a parked task is resumed with when it wakes up.
enum Wake {
    /// A `task.wait` call: the seconds actually waited since then.
    Elapsed(Instant),
    /// A `task.delay` call or a poller: these values.
    Args(Vec<NykVal>),
    /// A poller whose pump failed: this error is raised in the task.
    Fail(String),
    /// A background job finished: run on the main thread to produce results.
    Completion(background::Finish),
}

/// Pumps an event loop for up to the given time (it may return sooner) and
/// returns the events as an array table.
pub(crate) type PumpHook = Rc<dyn Fn(Duration) -> Result<NykVal, String>>;

#[derive(Default)]
struct Scheduler {
    /// Tasks for the next pass, in the order they were queued.
    deferred: VecDeque<(NykVal, Vec<NykVal>)>,
    /// Tasks waiting for a deadline; the sequence number keeps tasks with
    /// the same deadline in the order they started waiting.
    sleeping: BTreeMap<(Instant, u64), (NykVal, Wake)>,
    next_seq: u64,
    /// Tasks that are due but not resumed yet: woken pollers, and what a
    /// pass left over when it ran out of its time budget.
    ready: VecDeque<(NykVal, Wake)>,
    /// Tasks parked on an event pump, with the time their wait ends.
    pollers: VecDeque<(NykVal, Instant)>,
    /// How the pollers' events are pumped; set when one parks.
    pump: Option<PumpHook>,
    /// Coroutine ids of the threads started by `spawn`, `defer` or `delay`:
    /// only these park in extension calls.
    task_ids: HashSet<usize>,
    /// Tasks waiting on a background worker completion, keyed by job id.
    waiting: HashMap<u64, NykVal>,
    next_job_id: u64,
    inbox: Arc<Inbox>,
    /// How many tasks ended in an error.
    failed: usize,
}

impl Scheduler {
    fn sleep_until(&mut self, at: Instant, thread: NykVal, wake: Wake) {
        let seq = self.next_seq;
        self.next_seq += 1;
        self.sleeping.insert((at, seq), (thread, wake));
    }

    /// The earliest deadline among the sleepers and the pollers.
    fn earliest_deadline(&self) -> Option<Instant> {
        let sleeper = self.sleeping.first_key_value().map(|(k, _)| k.0);
        let poller = self.pollers.iter().map(|(_, at)| *at).min();
        match (sleeper, poller) {
            (Some(s), Some(p)) => Some(s.min(p)),
            (s, p) => s.or(p),
        }
    }

    /// Drops every queued resumption of `thread`.
    fn forget(&mut self, thread: NykVal) {
        let same = |v: &NykVal| v.raw == thread.raw;
        self.deferred.retain(|(t, _)| !same(t));
        self.sleeping.retain(|_, (t, _)| !same(t));
        self.pollers.retain(|(t, _)| !same(t));
        self.ready.retain(|(t, _)| !same(t));
        self.waiting.retain(|_, t| !same(t));
        if let Some(id) = corolib::handle_id(thread) {
            self.task_ids.remove(&id);
        }
    }
}

thread_local! {
    static SCHEDULER: RefCell<Scheduler> = RefCell::new(Scheduler::default());
    /// The error a failing pump raises in the poller resumed next.
    static WAKE_ERROR: RefCell<Option<String>> = const { RefCell::new(None) };
    /// The completion closure run on the main thread when a background-waiting
    /// task resumes.
    static WAKE_COMPLETION: RefCell<Option<background::Finish>> = const { RefCell::new(None) };
}

/// Marks the tasks that wait to be resumed, and with what, for the
/// collector.
pub(crate) fn mark_roots(marker: &mut crate::gc::Marker) {
    SCHEDULER.with_borrow(|s| {
        for (thread, args) in &s.deferred {
            marker.mark(*thread);
            marker.mark_all(args);
        }
        for (thread, wake) in s.sleeping.values().chain(&s.ready) {
            marker.mark(*thread);
            if let Wake::Args(args) = wake {
                marker.mark_all(args);
            }
        }
        marker.mark_all(s.pollers.iter().map(|(thread, _)| thread));
        marker.mark_all(s.waiting.values());
    });
}

/// Forgets that coroutine `id`, which is garbage, was a task.
pub(crate) fn forget_task(id: usize) {
    SCHEDULER.with_borrow_mut(|s| s.task_ids.remove(&id));
}

/// The thread for a `spawn`/`defer`/`delay` argument: a function becomes a
/// new coroutine, a thread is used as it is. Either way it is remembered as
/// a task.
fn task_thread(arg: Option<&NykVal>, func: &str, index: usize) -> Result<NykVal, String> {
    let thread = match arg {
        Some(&t) if corolib::handle_id(t).is_some() => t,
        Some(&f) if is_callable(f) => corolib::new_coroutine(f),
        _ => {
            return Err(format!(
                "bad argument #{} to '{}' (function or thread expected)",
                index, func
            ));
        }
    };
    if let Some(id) = corolib::handle_id(thread) {
        SCHEDULER.with_borrow_mut(|s| s.task_ids.insert(id));
    }
    Ok(thread)
}

/// A delay in seconds; nil means "as soon as possible".
fn seconds_arg(args: &[NykVal], index: usize, func: &str) -> Result<f64, String> {
    let seconds = match args.get(index) {
        None => 0.0,
        Some(v) if v.tag == crate::TAG_NIL => 0.0,
        Some(&v) => number(v).ok_or_else(|| {
            format!(
                "bad argument #{} to '{}' (number expected)",
                index + 1,
                func
            )
        })?,
    };
    if seconds.is_nan() || seconds < 0.0 {
        return Err(format!(
            "bad argument #{} to '{}' (seconds must be a non-negative number)",
            index + 1,
            func
        ));
    }
    Ok(seconds)
}

/// `now + seconds`, saturating far in the future for huge or infinite
/// delays instead of overflowing.
fn deadline(now: Instant, seconds: f64) -> Instant {
    deadline_after(
        now,
        Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX),
    )
}

/// `now + wait`, saturating far in the future instead of overflowing.
pub(crate) fn deadline_after(now: Instant, wait: Duration) -> Instant {
    now.checked_add(wait)
        .unwrap_or_else(|| now + Duration::from_secs(60 * 60 * 24 * 365 * 100))
}

/// Resumes `thread` the way `wake` says if it is still suspended. A task
/// that ends in an error is reported on stderr and counted; the other tasks
/// go on.
fn resume_with(thread: NykVal, wake: Wake) {
    if corolib::is_suspended(thread) {
        let args = match wake {
            Wake::Elapsed(since) => vec![crate::args::float(since.elapsed().as_secs_f64())],
            Wake::Args(args) => args,
            Wake::Fail(message) => {
                WAKE_ERROR.set(Some(message));
                Vec::new()
            }
            Wake::Completion(finish) => {
                WAKE_COMPLETION.set(Some(finish));
                Vec::new()
            }
        };
        let outcome = corolib::resume(thread, args);
        WAKE_ERROR.take();
        WAKE_COMPLETION.take();
        if let Err(message) = outcome {
            crate::flush_all();
            eprintln!("task error: {}", String::from_utf8_lossy(&message));
            SCHEDULER.with_borrow_mut(|s| s.failed += 1);
        }
    }
    // A finished task is no longer one; dropping it here keeps the set from
    // growing with every task a long-running program starts.
    if !corolib::is_suspended(thread)
        && let Some(id) = corolib::handle_id(thread)
    {
        SCHEDULER.with_borrow_mut(|s| s.task_ids.remove(&id));
    }
}

/// `task.spawn(f, ...)`: runs `f` (a function or thread) as a task right
/// away, until it first waits or yields, and returns its thread.
pub(crate) fn spawn(args: &[NykVal]) -> Res {
    let thread = task_thread(args.first(), "task.spawn", 1)?;
    resume_with(
        thread,
        Wake::Args(args.get(1..).unwrap_or_default().to_vec()),
    );
    Ok(vec![thread])
}

/// `task.defer(f, ...)`: runs `f` on the next scheduler pass.
pub(crate) fn defer(args: &[NykVal]) -> Res {
    let thread = task_thread(args.first(), "task.defer", 1)?;
    let rest = args.get(1..).unwrap_or_default().to_vec();
    SCHEDULER.with_borrow_mut(|s| s.deferred.push_back((thread, rest)));
    Ok(vec![thread])
}

/// `task.delay(seconds, f, ...)`: runs `f` once `seconds` have passed.
pub(crate) fn delay(args: &[NykVal]) -> Res {
    let seconds = seconds_arg(args, 0, "task.delay")?;
    let thread = task_thread(args.get(1), "task.delay", 2)?;
    let rest = args.get(2..).unwrap_or_default().to_vec();
    let at = deadline(Instant::now(), seconds);
    SCHEDULER.with_borrow_mut(|s| s.sleep_until(at, thread, Wake::Args(rest)));
    Ok(vec![thread])
}

/// `task.wait(seconds?)`: suspends the calling coroutine for `seconds` (by
/// default until the next scheduler pass) and returns the seconds actually
/// waited. Outside a coroutine that can yield, such as in the main chunk,
/// it blocks and runs the other tasks while it waits.
pub(crate) fn wait(args: &[NykVal]) -> Res {
    let seconds = seconds_arg(args, 0, "task.wait")?;
    let start = Instant::now();
    let at = deadline(start, seconds);
    if let Some(handle) = corolib::yieldable() {
        SCHEDULER.with_borrow_mut(|s| s.sleep_until(at, handle, Wake::Elapsed(start)));
        return corolib::suspend(Vec::new());
    }
    run_until(Some(at));
    Ok(vec![crate::args::float(start.elapsed().as_secs_f64())])
}

/// `task.cancel(thread)`: unschedules a task and closes its coroutine.
pub(crate) fn cancel(args: &[NykVal]) -> Res {
    let Some(&thread) = args.first().filter(|&&v| corolib::handle_id(v).is_some()) else {
        return Err("bad argument #1 to 'task.cancel' (thread expected)".to_string());
    };
    SCHEDULER.with_borrow_mut(|s| s.forget(thread));
    if let Err(msg) = corolib::close_handle(thread) {
        crate::raise(msg);
    }
    Ok(Vec::new())
}

/// Installs the function worker threads call after queuing a completion,
/// replacing any earlier one.
pub(crate) fn set_waker(waker: Waker) {
    SCHEDULER.with_borrow(|s| s.inbox.set_waker(waker));
}

/// Clears the installed waker, for tests sharing the thread-local scheduler.
#[cfg(test)]
pub(crate) fn clear_waker() {
    SCHEDULER.with_borrow(|s| s.inbox.clear_waker());
}

/// Removes a test job id and drains any pending completions from the shared
/// thread-local scheduler.
#[cfg(test)]
pub(crate) fn cancel_waiting(id: u64) {
    SCHEDULER.with_borrow_mut(|s| {
        s.waiting.remove(&id);
        let _ = s.inbox.drain();
    });
}

/// Whether a waker is installed.
pub(crate) fn has_waker() -> bool {
    SCHEDULER.with_borrow(|s| s.inbox.has_waker())
}

/// The running task's thread, if an extension called right here may park
/// it: inside a coroutine started by the task library, and not under a
/// native that called back into the program.
pub(crate) fn current_task() -> Option<NykVal> {
    let id = corolib::current()?;
    if !SCHEDULER.with_borrow(|s| s.task_ids.contains(&id)) {
        return None;
    }
    corolib::yieldable()
}

/// Parks the running task (`thread`, from [`current_task`]) as a poller
/// until `deadline` and yields. The task resumes with the events `pump`
/// returns, or with an empty array once the deadline passes; those become
/// the results of the extension function that parked it.
pub(crate) fn park_poller(thread: NykVal, deadline: Instant, pump: PumpHook) -> Res {
    SCHEDULER.with_borrow_mut(|s| {
        s.pump = Some(pump);
        s.pollers.push_back((thread, deadline));
    });
    let values = corolib::suspend(Vec::new())?;
    match WAKE_ERROR.take() {
        Some(message) => Err(message),
        None => Ok(values),
    }
}

/// Registers `thread` as waiting on a background worker job and returns the
/// job id plus the shared completion inbox.
pub(crate) fn expect_completion(thread: NykVal) -> (u64, Arc<Inbox>) {
    SCHEDULER.with_borrow_mut(|s| {
        let id = s.next_job_id;
        s.next_job_id += 1;
        s.waiting.insert(id, thread);
        (id, s.inbox.clone())
    })
}

/// Suspends the calling task until its background worker job completes, then
/// runs the job's `finish` closure on the main thread.
pub(crate) fn wait_for_completion() -> Res {
    let _ = corolib::suspend(Vec::new())?;
    match WAKE_COMPLETION.take() {
        Some(finish) => finish(),
        None => Err("background work did not deliver a result".to_string()),
    }
}

// ---- scheduling ---------------------------------------------------------------

fn empty_events() -> NykVal {
    table_of(Table::default())
}

/// Whether `events` is a table with something in its array part.
fn has_events(events: NykVal) -> bool {
    // SAFETY: table values point to tables of this runtime.
    events.tag == crate::TAG_TABLE
        && !unsafe { &*(events.raw as usize as *const Table) }
            .array
            .is_empty()
}

/// Serves the parked pollers: pumps the event loop for up to `wait`, wakes
/// the first poller with the events if there are any, then wakes every
/// poller whose deadline has passed with no events. A failing pump fails
/// them all. Does nothing while no poller is parked.
fn service_pollers(wait: Duration) {
    let Some(pump) = SCHEDULER.with_borrow(|s| (!s.pollers.is_empty()).then(|| s.pump.clone()))
    else {
        return;
    };
    // Out of the borrow: the pump runs extension code, which may call back.
    let pumped = match pump {
        Some(pump) => pump(wait),
        None => {
            std::thread::sleep(wait);
            Ok(empty_events())
        }
    };
    SCHEDULER.with_borrow_mut(|s| match pumped {
        Ok(events) => {
            if has_events(events)
                && let Some((thread, _)) = s.pollers.pop_front()
            {
                s.ready.push_back((thread, Wake::Args(vec![events])));
            }
            let now = Instant::now();
            for (thread, at) in std::mem::take(&mut s.pollers) {
                if at <= now {
                    s.ready
                        .push_back((thread, Wake::Args(vec![empty_events()])));
                } else {
                    s.pollers.push_back((thread, at));
                }
            }
        }
        Err(message) => {
            for (thread, _) in std::mem::take(&mut s.pollers) {
                s.ready.push_back((thread, Wake::Fail(message.clone())));
            }
        }
    });
}

/// Runs every task that is due now: woken pollers, the deferred queue and
/// the sleepers whose deadline has passed. Tasks queued while the pass runs
/// wait for the next one, so `task.wait()` in a loop cannot starve the
/// scheduler. With a `budget`, the pass stops once that much time has gone
/// by and leaves the rest for the next pass (one task still runs until it
/// yields, so the budget is not a hard limit). Returns whether anything was
/// resumed.
fn run_pass(budget: Option<Duration>) -> bool {
    let start = Instant::now();
    service_pollers(Duration::ZERO);
    let due = SCHEDULER.with_borrow_mut(|s| {
        for completion in s.inbox.drain() {
            if let Some(thread) = s.waiting.remove(&completion.id) {
                s.ready
                    .push_back((thread, Wake::Completion(completion.finish)));
            }
        }
        let deferred = std::mem::take(&mut s.deferred);
        s.ready.extend(
            deferred
                .into_iter()
                .map(|(thread, args)| (thread, Wake::Args(args))),
        );
        while let Some(entry) = s.sleeping.first_entry() {
            if entry.key().0 > start {
                break;
            }
            let due = entry.remove();
            s.ready.push_back(due);
        }
        s.ready.len()
    });
    let mut ran = false;
    for _ in 0..due {
        if ran && budget.is_some_and(|b| start.elapsed() >= b) {
            break;
        }
        let Some((thread, wake)) = SCHEDULER.with_borrow_mut(|s| s.ready.pop_front()) else {
            break;
        };
        resume_with(thread, wake);
        ran = true;
    }
    ran
}

/// Runs tasks until `until` passes, or with `None` until no task is left
/// waiting, sleeping while nothing is due. While a task is parked on an
/// event pump it waits in the event loop instead, so input is handled as
/// it arrives.
fn run_until(until: Option<Instant>) {
    loop {
        let ran = run_pass(None);
        if until.is_some_and(|u| u <= Instant::now()) {
            return;
        }
        if ran {
            continue;
        }
        let (next, polling, has_waiting, inbox) = SCHEDULER.with_borrow(|s| {
            (
                s.earliest_deadline(),
                !s.pollers.is_empty(),
                !s.waiting.is_empty(),
                s.inbox.clone(),
            )
        });
        let wake = match (next, until) {
            (Some(n), Some(u)) => Some(n.min(u)),
            (Some(n), None) => Some(n),
            (None, Some(u)) => Some(u),
            (None, None) if has_waiting => None,
            // A poller has a deadline, so none is parked and no background
            // job is waiting.
            (None, None) => return,
        };
        let wait = match wake {
            Some(w) => w.saturating_duration_since(Instant::now()),
            None => Duration::from_millis(200),
        };
        if polling {
            if has_waiting && !inbox.is_empty() {
                continue;
            }
            let cap = if has_waiting && !inbox.has_waker() {
                wait.min(Duration::from_millis(10))
            } else {
                wait
            };
            service_pollers(cap);
        } else if has_waiting {
            inbox.wait_timeout(wait);
        } else if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

/// Runs the tasks that are due right now for about `budget` at most and
/// leaves the rest for the next call (`api->run_tasks`).
pub(crate) fn run_for(budget: Duration) {
    run_pass(Some(budget));
}

/// How often a caller that cannot sleep on the completion queue and has no
/// waker installed should look for finished background work.
const COMPLETION_POLL: Duration = Duration::from_millis(20);

/// When the next task is due: now if one is ready or deferred, otherwise
/// the earliest sleeper or poller deadline, or `None` when no task is
/// waiting (`api->next_due`). While background work is outstanding and no
/// waker is installed, it is at most `COMPLETION_POLL` away.
pub(crate) fn next_due() -> Option<Instant> {
    SCHEDULER.with_borrow(|s| {
        let now = Instant::now();
        if !s.deferred.is_empty() || !s.ready.is_empty() || !s.inbox.is_empty() {
            return Some(now);
        }
        let sleeper = s.earliest_deadline();
        if s.waiting.is_empty() || s.inbox.has_waker() {
            return sleeper;
        }
        let poll = now + COMPLETION_POLL;
        Some(sleeper.map_or(poll, |d| d.min(poll)))
    })
}

/// Called once the main chunk has returned: runs the scheduler until every
/// task has finished or is suspended without a wake-up, then fails the
/// program if any task raised an error.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_finish() {
    run_until(None);
    match SCHEDULER.with_borrow_mut(|s| std::mem::take(&mut s.failed)) {
        0 => {}
        1 => fail("a task raised an error"),
        n => fail(&format!("{} tasks raised an error", n)),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    #[test]
    fn next_due_and_waker_track_background_work() {
        clear_waker();
        let (id, inbox) = expect_completion(NykVal::NIL);

        // Without a waker, `next_due` returns a bounded polling deadline.
        let before = Instant::now();
        let due = next_due().expect("waiting job should produce a poll deadline");
        assert!(due <= before + COMPLETION_POLL + Duration::from_millis(5));

        // Installing a waker suppresses polling until a completion arrives.
        let wakes = Arc::new(AtomicUsize::new(0));
        let wakes_bg = wakes.clone();
        set_waker(Arc::new(move || {
            wakes_bg.fetch_add(1, Ordering::SeqCst);
        }));
        assert!(has_waker());
        assert!(next_due().is_none());

        // Pushing a completion from a worker thread invokes the waker and
        // makes `next_due` immediately ready.
        std::thread::spawn(move || {
            inbox.push(background::Completion {
                id,
                finish: Box::new(|| Ok(Vec::new())),
            });
        })
        .join()
        .expect("worker thread");
        assert_eq!(wakes.load(Ordering::SeqCst), 1);
        assert!(next_due().is_some());

        cancel_waiting(id);
        clear_waker();
    }
}
