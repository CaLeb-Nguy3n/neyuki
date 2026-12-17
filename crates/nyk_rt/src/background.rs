//! Blocking work that runs off the main thread while a task waits, ported
//! from the VM's `src/vm/libs/background.rs`.
//!
//! Inside a yieldable task (a coroutine started by `task.spawn`, `task.defer`
//! or `task.delay`), `work` runs on a shared worker pool and only that task
//! suspends until completion; everywhere else (the main chunk, plain
//! coroutines, or inside native callbacks) `work` and `finish` run in place.

use std::collections::VecDeque;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::Duration;

use crate::{NykVal, tasklib};

/// At most this many worker threads run at once; jobs beyond that queue up.
pub(crate) const MAX_WORKERS: usize = 16;

/// A worker with nothing to do for this long exits; the pool grows back on
/// demand.
const IDLE_EXIT: Duration = Duration::from_secs(30);

/// What a finished job hands back to the main thread.
pub(crate) type Finish = Box<dyn FnOnce() -> Result<Vec<NykVal>, String> + Send>;

/// A finished job, identified by the id the scheduler filed its task under.
pub(crate) struct Completion {
    pub id: u64,
    pub finish: Finish,
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct Queue {
    jobs: VecDeque<Job>,
    workers: usize,
    idle: usize,
}

struct Pool {
    queue: Mutex<Queue>,
    wake: Condvar,
}

fn pool() -> &'static Pool {
    static POOL: OnceLock<Pool> = OnceLock::new();
    POOL.get_or_init(|| Pool {
        queue: Mutex::new(Queue::default()),
        wake: Condvar::new(),
    })
}

fn submit(job: Job) {
    let pool = pool();
    let mut queue = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
    queue.jobs.push_back(job);
    if queue.jobs.len() > queue.idle && queue.workers < MAX_WORKERS {
        let spawned = std::thread::Builder::new()
            .name("neyuki-worker".to_string())
            .spawn(worker);
        match spawned {
            Ok(_) => queue.workers += 1,
            Err(_) if queue.workers == 0 => {
                let job = queue.jobs.pop_back().expect("the job was just queued");
                drop(queue);
                job();
                return;
            }
            Err(_) => {}
        }
    }
    pool.wake.notify_one();
}

fn worker() {
    let pool = pool();
    loop {
        let job = {
            let mut queue = pool.queue.lock().unwrap_or_else(|e| e.into_inner());
            loop {
                if let Some(job) = queue.jobs.pop_front() {
                    break job;
                }
                queue.idle += 1;
                let (guard, timeout) = pool
                    .wake
                    .wait_timeout(queue, IDLE_EXIT)
                    .unwrap_or_else(|e| e.into_inner());
                queue = guard;
                queue.idle -= 1;
                if timeout.timed_out() && queue.jobs.is_empty() {
                    queue.workers -= 1;
                    return;
                }
            }
        };
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    }
}

/// Runs `work` off the main thread while the calling task waits, or in place
/// where the caller cannot yield.
pub(crate) fn run<T, W, F>(work: W, finish: F) -> Result<Vec<NykVal>, String>
where
    T: Send + 'static,
    W: FnOnce() -> Result<T, String> + Send + 'static,
    F: FnOnce(T) -> Result<Vec<NykVal>, String> + Send + 'static,
{
    let Some(thread) = tasklib::current_task() else {
        let value = work()?;
        return finish(value);
    };
    let (id, inbox) = tasklib::expect_completion(thread);
    submit(Box::new(move || {
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
            .unwrap_or_else(|_| Err("background work panicked".to_string()));
        let finish: Finish = Box::new(move || finish(outcome?));
        inbox.push(Completion { id, finish });
    }));
    tasklib::wait_for_completion()
}
