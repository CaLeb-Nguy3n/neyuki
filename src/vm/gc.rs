//! The cycle collector. Values are reference counted; this incremental
//! tri-color mark-and-sweep frees the tables and closures that only keep each
//! other alive, in slices small enough that no frame of a game loop sees a
//! pause that grows with the heap.
//!
//! # Design
//!
//! Reference counting frees most garbage at once. The collector only finds
//! cycles, and its result is always checked against the reference counts: a
//! table that something outside the collector's graph still holds (a Rust
//! local, a native library) is *spared* together with everything it reaches,
//! whatever its color says. So a missed barrier can cost precision (a weak
//! entry or a finalizer that is late) but cannot free a live value; the
//! barriers below are still placed everywhere they belong, and
//! [`GcTracker::verify_tricolor`] checks them in tests.
//!
//! A cycle goes through four states, each advanced a bounded amount per
//! step:
//!
//! 1. `Propagate`: the roots (stack, globals, frames, modules, hooks, task
//!    state) are marked, then gray tables are traversed `budget` slots at a
//!    time while the program runs. Objects made meanwhile are white.
//! 2. Atomic (the end of `Propagate`, `finish_mark`): the roots are marked
//!    again, tables that own a coroutine are traversed again (a coroutine's
//!    stack changes with no barrier), and the gray stack is drained. This is
//!    the only unsliced marking and depends on what the program changed
//!    during the cycle, not on the heap.
//! 3. `Scan`: the tracked tables are walked in slices (a cursor over a dense
//!    array) to collect the unmarked ones and to forget tables refcounting
//!    already freed. Then, at once, the finalizer queue and the spared set
//!    are worked out (`build_plan`), which depends on the garbage found, and
//!    finalizers run.
//! 4. `Sweep`: the garbage is cleared in slices. At the end the epoch moves
//!    on; colors are only valid in the epoch they were painted in, so every
//!    object turns white at once, with no walk over the heap.
//!
//! ## Barriers
//!
//! The invariant during `Propagate` is that no black table refers to a white
//! one. Wherever the program stores a value into an existing object it must
//! keep it:
//!
//! - Table stores (the interpreters' set instructions, `table_set`, `rawset`,
//!   `table.insert`/`table.move`) and `setmetatable` use the backward barrier
//!   [`GcTracker::write_barrier`]: a black table that receives a possibly
//!   white value (a closure counts as white) turns gray again.
//! - A closed upvalue is a cell with no object of its own to gray, so closing
//!   one or storing into one uses the forward barrier
//!   [`GcTracker::barrier_value`]: the stored value is marked.
//! - The stack and registers need no barrier: they are roots, marked again in
//!   the atomic phase, as are the other VM-owned roots.
//! - Coroutine state lives in the table that owns it and is traversed again
//!   in the atomic phase.
//! - Tables made during the cycle start white (and in `young`, which every
//!   slice promotes first so marking can see them).
//!
//! Both barriers are no-ops unless the state is `Propagate`.
//!
//! ## Pacing
//!
//! A cycle starts when the heap reaches `threshold` (`pause` percent of what
//! the last cycle left, at least 1 MiB). After that every `step_bytes`
//! (default 8 KiB, Lua's `stepsize`) of allocation triggers one slice of
//! `bytes * stepmul / 100 / 4` slots of work (a slot is a value looked at),
//! so with the default `stepmul` of 200 the collector looks at 8 values for
//! each 64-byte table the program makes, which finishes a cycle well before
//! the heap doubles. The worst pause is one slice, plus one table that is
//! itself huge, plus the atomic phase and the finalizers; it scales with the
//! step size, not with the heap. `collectgarbage("collect")` abandons a cycle
//! under way and runs a full one.
//!
//! ## Finalizers and weak tables
//!
//! Weak tables skip their weak links while marking and are listed
//! (`weak_marked`) so pruning and the live-weak-holder correction visit only
//! them. Finalizers run at the end of `Scan`, in one go and newest first,
//! exactly as in a stop-the-world collection, because they are user code; a
//! slow finalizer is a pause this design does not bound. `__gc` tables are
//! pinned until settled, so refcounting cannot free one early.
//!
//! ## Not bounded yet
//!
//! `sweep_begin` still walks the buffers once, and traversing one table is
//! atomic. The native runtime (`crates/nyk_rt/src/gc.rs`) is still
//! stop-the-world.

use std::cell::RefCell;
use std::rc::{Rc, Weak};

use crate::vm::buffer::VmBuffer;
use crate::vm::hash::{FxHashMap, FxHashSet};
use crate::vm::value::{StrRef, Upvalue, Value, ValueView, VmClosure, VmTable};

/// The VM's global table, passed in as a GC root.
pub type Globals = FxHashMap<StrRef, Value>;

/// Values the collector manages: marking anything else is a no-op, so
/// weak tables only need to skip these.
fn is_collectible(val: &Value) -> bool {
    val.is_table() || val.is_buffer()
}

/// True when the table's metatable declares weak values (`__mode` containing 'v').
pub fn table_weak_values(t: &Rc<RefCell<VmTable>>) -> bool {
    t.borrow()
        .metatable
        .as_ref()
        .and_then(|mt| mt.borrow().fields.get("__mode").cloned())
        .and_then(|v| v.as_str().map(|s| s.contains('v')))
        .unwrap_or(false)
}

/// True when the table's metatable declares weak keys (`__mode` containing 'k').
pub fn table_weak_keys(t: &Rc<RefCell<VmTable>>) -> bool {
    t.borrow()
        .metatable
        .as_ref()
        .and_then(|mt| mt.borrow().fields.get("__mode").cloned())
        .and_then(|v| v.as_str().map(|s| s.contains('k')))
        .unwrap_or(false)
}

/// True when the table has weak keys, weak values, or both.
pub fn table_is_weak(t: &Rc<RefCell<VmTable>>) -> bool {
    t.borrow()
        .metatable
        .as_ref()
        .and_then(|mt| mt.borrow().fields.get("__mode").cloned())
        .and_then(|v| v.as_str().map(|s| s.contains('v') || s.contains('k')))
        .unwrap_or(false)
}

/// The `__gc` handler on a table's metatable, if it is callable.
fn gc_handler(t: &Rc<RefCell<VmTable>>) -> Option<Value> {
    let mt = t.try_borrow().ok()?.metatable.clone()?;
    let handler = mt.try_borrow().ok()?.fields.get("__gc").cloned()?;
    if handler.is_callable() {
        Some(handler)
    } else {
        None
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum GcColor {
    White,
    Gray,
    Black,
}

pub struct GcHeader {
    /// Only meaningful while `epoch` is the tracker's current epoch; see
    /// [`GcHeader::shade`].
    pub color: GcColor,
    /// The cycle `color` was painted in. A header from an earlier cycle is
    /// white whatever `color` says, so ending a cycle repaints the whole heap
    /// by bumping the tracker's epoch instead of walking it.
    pub epoch: u64,
    pub size: usize,
    /// Creation order; finalizers run newest-first (Lua: reverse chronological).
    pub alloc_id: u64,
    /// True once the `__gc` finalizer has run; never runs twice.
    pub finalized: bool,
}

impl GcHeader {
    fn new_white(epoch: u64, size: usize, alloc_id: u64, finalized: bool) -> Self {
        Self {
            color: GcColor::White,
            epoch: epoch.wrapping_sub(1),
            size,
            alloc_id,
            finalized,
        }
    }

    /// The color in the cycle `epoch`: anything not painted in it is white.
    #[inline]
    pub fn shade(&self, epoch: u64) -> GcColor {
        if self.epoch == epoch {
            self.color
        } else {
            GcColor::White
        }
    }

    #[inline]
    fn paint(&mut self, epoch: u64, color: GcColor) {
        self.color = color;
        self.epoch = epoch;
    }

    #[inline]
    fn whiten(&mut self, epoch: u64) {
        self.color = GcColor::White;
        self.epoch = epoch.wrapping_sub(1);
    }
}

#[derive(PartialEq, Eq, Debug, Clone, Copy)]
pub enum GCState {
    /// No cycle is running.
    Pause,
    /// Marking from the roots in slices while the program runs.
    Propagate,
    /// Marking is finished; walking the tracked tables in slices to find
    /// the unmarked ones.
    Scan,
    /// Clearing the garbage in slices.
    Sweep,
}

/// What the collector keeps per table.
pub type TableEntry = (Weak<RefCell<VmTable>>, GcHeader);

struct TableSlot {
    ptr: *const RefCell<VmTable>,
    entry: TableEntry,
}

/// The tracked tables: a map by address on top of a dense array, so a
/// collection can walk them with a cursor that stays valid while the
/// program adds tables. Removal swaps the last slot into the hole, which
/// the scan accounts for by visiting from the end towards the start.
#[derive(Default)]
pub struct TableSet {
    index: FxHashMap<*const RefCell<VmTable>, usize>,
    slots: Vec<TableSlot>,
}

impl TableSet {
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn contains_key(&self, ptr: &*const RefCell<VmTable>) -> bool {
        self.index.contains_key(ptr)
    }

    #[inline]
    pub fn get(&self, ptr: &*const RefCell<VmTable>) -> Option<&TableEntry> {
        let &i = self.index.get(ptr)?;
        Some(&self.slots[i].entry)
    }

    #[inline]
    pub fn get_mut(&mut self, ptr: &*const RefCell<VmTable>) -> Option<&mut TableEntry> {
        let &i = self.index.get(ptr)?;
        Some(&mut self.slots[i].entry)
    }

    pub fn insert(&mut self, ptr: *const RefCell<VmTable>, entry: TableEntry) {
        if let Some(&i) = self.index.get(&ptr) {
            self.slots[i].entry = entry;
            return;
        }
        self.index.insert(ptr, self.slots.len());
        self.slots.push(TableSlot { ptr, entry });
    }

    pub fn remove(&mut self, ptr: &*const RefCell<VmTable>) -> Option<TableEntry> {
        let &i = self.index.get(ptr)?;
        Some(self.remove_at(i))
    }

    /// Removes slot `i`; the last slot moves into its place.
    fn remove_at(&mut self, i: usize) -> TableEntry {
        let slot = self.slots.swap_remove(i);
        self.index.remove(&slot.ptr);
        if let Some(moved) = self.slots.get(i) {
            self.index.insert(moved.ptr, i);
        }
        slot.entry
    }

    pub fn values(&self) -> impl Iterator<Item = &TableEntry> {
        self.slots.iter().map(|slot| &slot.entry)
    }
}

pub struct GcTracker {
    pub bytes_allocated: usize,
    pub total_allocations: usize,
    pub threshold: usize,
    /// How much collection work each allocated byte pays for, in percent
    /// (Lua's `stepmul`).
    pub step_multiplier: usize,
    /// A cycle starts when the heap reaches this percentage of what the last
    /// cycle left (Lua's `pause`).
    pub pause_multiplier: usize,
    /// Bytes allocated between two steps of a running cycle.
    pub step_bytes: usize,
    pub is_running: bool,

    /// The current cycle number; see [`GcHeader::epoch`].
    pub epoch: u64,
    pub state: GCState,
    pub tables: TableSet,
    pub buffers: FxHashMap<*const RefCell<VmBuffer>, (Weak<RefCell<VmBuffer>>, GcHeader)>,
    /// Tables registered since the last promotion, with their size and
    /// creation id. Most die young, so only those still alive when a
    /// collection starts are moved into `tables`.
    pub young: Vec<(Weak<RefCell<VmTable>>, usize, u64)>,
    pub gray_stack: Vec<*const RefCell<VmTable>>,
    pub last_freed: usize,
    /// Next table creation id (see `GcHeader::alloc_id`).
    pub next_alloc_id: u64,
    /// Strong refs to tables carrying a callable `__gc`, held so plain
    /// refcounting cannot destroy them before a sweep runs their
    /// finalizer. Entries leave here exactly once: at settle time, or
    /// when the metatable stops providing `__gc`. Never scanned as roots.
    pub pinned: FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
    /// True while a GC collection or finalizer pass is active on this VM,
    /// preventing reentrant `collectgarbage` calls from corrupting cycle state.
    pub in_gc: bool,
    /// Unreachable closed upvalues participating in dead cycles, paired with
    /// their counted dead-set strong references so `sweep_begin` clears only
    /// upvalues with no external live holder.
    pending_doomed_upvals: Vec<(Rc<Upvalue>, usize)>,
    /// Incremental sweep cursor: remaining work when `sweeping` is true.
    /// Plain tables still to clear, buffers still to remove, and the freed
    /// accumulator shared across slices. Weak tables are pruned eagerly in
    /// `sweep_begin` while doomed objects are still alive, avoiding ABA reuse.
    pub sweep_plain: Vec<Rc<RefCell<VmTable>>>,
    pub sweep_buf_remove: Vec<*const RefCell<VmBuffer>>,
    pub sweep_freed: usize,
    pub sweeping: bool,
    /// Consecutive nursery-only reaps since the last full cycle collection,
    /// bounded so even small unreachable cycles or pending `__gc`/weak entries
    /// are still collected promptly under steady acyclic churn.
    pub nursery_reaps_since_cycle: u8,

    /// Tables with weak keys or values that marking has traversed this cycle
    /// (possibly more than once); the only ones weak pruning has to visit.
    weak_marked: Vec<*const RefCell<VmTable>>,
    /// Tables that own a coroutine, traversed this cycle. A coroutine's
    /// stack changes without any barrier, so the atomic phase traverses
    /// these again (as Lua does with its threads).
    co_marked: Vec<*const RefCell<VmTable>>,
    /// Tables that were borrowed when marking reached them; tried again in
    /// the atomic phase.
    retry_gray: Vec<*const RefCell<VmTable>>,
    /// Bytes of tables found dead (freed by refcounting) since the cycle
    /// began, left for `sweep_begin` to subtract.
    cycle_dropped: usize,
    /// Bytes allocated since the last step.
    alloc_debt: usize,
    /// The scan walks `tables` from here down to 0.
    scan_cursor: usize,
    /// The unmarked live tables the scan found so far.
    scan_white: FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
}

/// Sweep work extracted for the driver: plain garbage to clear, the
/// finalizer queue (newest first), and candidate unmarked tables retained
/// for post-finalizer resurrection analysis when `queue` is non-empty.
/// Nothing is cleared or recolored yet.
pub struct SweepPlan {
    pub plain: Vec<Rc<RefCell<VmTable>>>,
    /// Bytes of the tables refcounting freed since the last cycle.
    pub dropped: usize,
    pub queue: Vec<(Rc<RefCell<VmTable>>, Value)>,
    pub candidates: FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
}

struct WhitePartition {
    plain: Vec<Rc<RefCell<VmTable>>>,
    queue: Vec<(Rc<RefCell<VmTable>>, Value)>,
    doomed_upvals: Vec<(Rc<Upvalue>, usize)>,
}

#[derive(Default)]
struct SpareState {
    tables: FxHashSet<*const RefCell<VmTable>>,
    closures: FxHashSet<*const VmClosure>,
    upvals: FxHashSet<*const Upvalue>,
    table_frontier: Vec<Rc<RefCell<VmTable>>>,
    closure_frontier: Vec<Rc<VmClosure>>,
    upval_frontier: Vec<Rc<Upvalue>>,
}

impl SpareState {
    fn spare_table(
        &mut self,
        rc: &Rc<RefCell<VmTable>>,
        white_tables: &FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
        queued: &FxHashSet<*const RefCell<VmTable>>,
    ) {
        let ptr = Rc::as_ptr(rc);
        if white_tables.contains_key(&ptr) && !queued.contains(&ptr) && self.tables.insert(ptr) {
            self.table_frontier.push(Rc::clone(rc));
        }
    }

    fn spare_closure(&mut self, rc: Rc<VmClosure>) {
        if self.closures.insert(Rc::as_ptr(&rc)) {
            self.closure_frontier.push(rc);
        }
    }

    fn spare_upval(&mut self, rc: Rc<Upvalue>) {
        if self.upvals.insert(Rc::as_ptr(&rc)) {
            self.upval_frontier.push(rc);
        }
    }

    fn spare_val(
        &mut self,
        val: &Value,
        white_tables: &FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
        queued: &FxHashSet<*const RefCell<VmTable>>,
    ) {
        match val.view() {
            ValueView::Table(t) => {
                let ptr = t.as_ptr();
                if white_tables.contains_key(&ptr)
                    && !queued.contains(&ptr)
                    && self.tables.insert(ptr)
                {
                    self.table_frontier.push(t.to_rc());
                }
            }
            ValueView::Closure(c) => {
                let ptr = c.as_ptr();
                if self.closures.insert(ptr) {
                    self.closure_frontier.push(c.to_rc());
                }
            }
            _ => {}
        }
    }

    fn propagate(
        &mut self,
        white_tables: &FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
        queued: &FxHashSet<*const RefCell<VmTable>>,
    ) {
        while !self.table_frontier.is_empty()
            || !self.closure_frontier.is_empty()
            || !self.upval_frontier.is_empty()
        {
            while let Some(rc) = self.table_frontier.pop() {
                let Ok(tbl) = rc.try_borrow() else {
                    continue;
                };
                for val in tbl.array.iter().chain(tbl.fields.values()) {
                    self.spare_val(val, white_tables, queued);
                }
                for (key, val) in tbl.general.iter().flat_map(|g| g.values()) {
                    self.spare_val(key, white_tables, queued);
                    self.spare_val(val, white_tables, queued);
                }
                if let Some(mt) = &tbl.metatable {
                    self.spare_table(mt, white_tables, queued);
                }
                if let Some(co) = &tbl.co_state
                    && let Ok(state) = co.try_borrow()
                {
                    self.spare_val(&state.func, white_tables, queued);
                    for val in &state.stack {
                        self.spare_val(val, white_tables, queued);
                    }
                    for val in &state.yield_values {
                        self.spare_val(val, white_tables, queued);
                    }
                    for frame in &state.frames {
                        self.spare_closure(Rc::clone(&frame.closure));
                        for val in frame.varargs() {
                            self.spare_val(val, white_tables, queued);
                        }
                    }
                    for (_, uv) in &state.open_upvalues {
                        if !uv.is_open() {
                            self.spare_upval(Rc::clone(uv));
                        }
                    }
                }
            }
            while let Some(c) = self.closure_frontier.pop() {
                for uv in &c.upvalues {
                    if !uv.is_open() {
                        self.spare_upval(Rc::clone(uv));
                    }
                }
            }
            while let Some(uv) = self.upval_frontier.pop() {
                uv.with_closed(|val| self.spare_val(val, white_tables, queued));
            }
        }
    }
}

impl Default for GcTracker {
    fn default() -> Self {
        Self::new()
    }
}

/// Default for `step_bytes`: 8 KiB, Lua's default `stepsize` of 2^13.
pub const DEFAULT_STEP_BYTES: usize = 1 << 13;

/// The least work one traversed table costs, in slots (a slot is a value,
/// or an entry to look at).
const TABLE_BASE_COST: usize = 4;

impl GcTracker {
    pub fn new() -> Self {
        Self {
            bytes_allocated: 0,
            total_allocations: 0,
            threshold: 1024 * 1024, // 1 MB
            step_multiplier: 200,
            pause_multiplier: 200,
            step_bytes: DEFAULT_STEP_BYTES,
            is_running: true,

            epoch: 1,
            state: GCState::Pause,
            tables: TableSet::default(),
            buffers: FxHashMap::default(),
            young: Vec::new(),
            gray_stack: Vec::new(),
            last_freed: 0,
            next_alloc_id: 0,
            pinned: FxHashMap::default(),
            in_gc: false,
            pending_doomed_upvals: Vec::new(),
            sweep_plain: Vec::new(),
            sweep_buf_remove: Vec::new(),
            sweep_freed: 0,
            sweeping: false,
            nursery_reaps_since_cycle: 0,

            weak_marked: Vec::new(),
            co_marked: Vec::new(),
            retry_gray: Vec::new(),
            cycle_dropped: 0,
            alloc_debt: 0,
            scan_cursor: 0,
            scan_white: FxHashMap::default(),
        }
    }

    /// Pin a table with a finalizer: the tracker itself keeps it alive so
    /// refcounting alone can never destroy it before its `__gc` runs.
    /// Idempotent, and a no-op once the table has already been finalized.
    pub fn pin_table(&mut self, rc: &Rc<RefCell<VmTable>>) {
        let ptr = Rc::as_ptr(rc);
        if self.tables.get(&ptr).is_some_and(|(_, h)| h.finalized) {
            return;
        }
        self.pinned.insert(ptr, rc.clone());
    }

    /// Release a pin (metatable lost its callable `__gc`, or the table was
    /// settled). Back to plain refcounting + sweep rules afterwards.
    pub fn unpin_table(&mut self, table: *const RefCell<VmTable>) {
        self.pinned.remove(&table);
    }

    /// Records that a table's `__gc` finalizer has been dispatched so it never
    /// runs twice.
    pub fn mark_finalized(&mut self, table: *const RefCell<VmTable>) {
        if let Some((_, header)) = self.tables.get_mut(&table) {
            header.finalized = true;
        }
    }

    pub fn register_table(&mut self, rc: &Rc<RefCell<VmTable>>) {
        let size = 64 + rc.borrow().array.capacity() * std::mem::size_of::<Value>();
        self.register_table_sized(rc, size);
    }

    pub fn register_table_sized(&mut self, rc: &Rc<RefCell<VmTable>>, size: usize) {
        self.bytes_allocated += size;
        self.alloc_debt += size;
        self.total_allocations += 1;
        let alloc_id = self.next_alloc_id;
        self.next_alloc_id = self.next_alloc_id.wrapping_add(1);
        self.young.push((Rc::downgrade(rc), size, alloc_id));
    }

    #[inline]
    fn is_tracked_fast(&self, ptr: *const RefCell<VmTable>) -> bool {
        if self.tables.contains_key(&ptr) {
            return true;
        }
        for (w, _, _) in self.young.iter().rev().take(8) {
            if std::ptr::eq(w.as_ptr(), ptr) {
                return true;
            }
        }
        false
    }

    /// Ensures `rc` is tracked by the collector without double-registering
    /// tables already in `tables` or `young`.
    #[inline]
    pub fn ensure_table_registered(&mut self, rc: &Rc<RefCell<VmTable>>) {
        if self.is_tracked_fast(Rc::as_ptr(rc)) {
            return;
        }
        self.ensure_table_registered_slow(rc);
    }

    /// Fast-path variant of [`Self::ensure_table_registered`] for a `Value`
    /// holding a table, avoiding cloning the `Rc` when already tracked.
    #[inline]
    pub fn ensure_table_val_registered(&mut self, table: &Value) {
        let Some(t) = table.as_table() else {
            return;
        };
        if self.is_tracked_fast(t.as_ptr()) {
            return;
        }
        self.ensure_table_registered_slow(&t.to_rc());
    }

    #[cold]
    fn ensure_table_registered_slow(&mut self, rc: &Rc<RefCell<VmTable>>) {
        if self.state == GCState::Pause {
            self.reap_young();
        } else {
            self.cycle_dropped += self.drain_young();
        }
        if !self.tables.contains_key(&Rc::as_ptr(rc)) {
            self.register_table(rc);
        }
    }

    /// Registers every untracked table and buffer reachable from `root`
    /// (for freshly constructed native result trees like `json.decode`,
    /// `toml.decode`, `yaml.decode`, `csv.decode`, and `http`).
    pub fn register_value_tree(&mut self, root: &Value) {
        if !(root.is_table() || root.is_buffer()) {
            return;
        }
        if !self.young.is_empty() {
            if self.state == GCState::Pause {
                self.reap_young();
            } else {
                self.cycle_dropped += self.drain_young();
            }
        }
        let mut stack = vec![root.clone()];
        let mut seen_tables: FxHashSet<*const RefCell<VmTable>> = FxHashSet::default();
        let mut seen_buffers: FxHashSet<*const RefCell<VmBuffer>> = FxHashSet::default();
        while let Some(val) = stack.pop() {
            match val.view() {
                ValueView::Table(t) => {
                    if crate::vm::libs::json::is_null(&val) {
                        continue;
                    }
                    let ptr = t.as_ptr();
                    if !seen_tables.insert(ptr) {
                        continue;
                    }
                    let rc = t.to_rc();
                    if !self.tables.contains_key(&ptr) {
                        self.register_table(&rc);
                    }
                    if let Ok(tbl) = rc.try_borrow() {
                        stack.extend(tbl.array.iter().cloned());
                        stack.extend(tbl.fields.values().cloned());
                        if let Some(general) = &tbl.general {
                            for (k, v) in general.values() {
                                stack.push(k.clone());
                                stack.push(v.clone());
                            }
                        }
                        if let Some(mt) = &tbl.metatable {
                            stack.push(Value::table(Rc::clone(mt)));
                        }
                    }
                }
                ValueView::Buffer(b) => {
                    let ptr = b.as_ptr();
                    if seen_buffers.insert(ptr) && !self.buffers.contains_key(&ptr) {
                        self.register_buffer(&b.to_rc());
                    }
                }
                _ => {}
            }
        }
    }

    /// Drains `young`, dropping entries already freed by refcounting and
    /// promoting every surviving entry into `tables` so survivors are never
    /// rescanned on subsequent nursery reaps. Promoted tables are white.
    /// Returns the bytes dropped without mutating `bytes_allocated`.
    fn drain_young(&mut self) -> usize {
        let mut dropped = 0;
        let epoch = self.epoch;
        for (weak, size, alloc_id) in std::mem::take(&mut self.young) {
            if weak.strong_count() == 0 {
                dropped += size;
            } else {
                let ptr = weak.as_ptr();
                if self.tables.contains_key(&ptr) {
                    dropped += size;
                } else {
                    let header = GcHeader::new_white(epoch, size, alloc_id, false);
                    self.tables.insert(ptr, (weak, header));
                }
            }
        }
        dropped
    }

    /// Reaps dead nursery entries and promotes survivors into `tables`,
    /// subtracting the reclaimed bytes from `bytes_allocated`. Safe even when
    /// `__gc` tables or weak tables exist because any live or pinned entry
    /// still has `strong_count > 0` and is promoted rather than dropped.
    pub fn reap_young(&mut self) -> usize {
        let dropped = self.drain_young();
        self.bytes_allocated = self.bytes_allocated.saturating_sub(dropped);
        dropped
    }

    /// Moves the young tables that are still alive into `tables` and
    /// returns the bytes of those that already died (left for `sweep_begin`
    /// to subtract from `bytes_allocated`).
    pub fn flush_young(&mut self) -> usize {
        self.drain_young()
    }

    pub fn register_buffer(&mut self, rc: &Rc<RefCell<VmBuffer>>) {
        let ptr = Rc::as_ptr(rc);
        let size = 32 + rc.borrow().len();
        self.bytes_allocated += size;
        self.alloc_debt += size;
        self.total_allocations += 1;
        self.buffers.insert(
            ptr,
            (
                Rc::downgrade(rc),
                GcHeader::new_white(self.epoch, size, 0, true),
            ),
        );
    }

    // ---- barriers ------------------------------------------------------------------

    /// True while marking is in progress, so the program must run its
    /// write barriers.
    #[inline(always)]
    pub fn is_marking(&self) -> bool {
        self.state == GCState::Propagate
    }

    /// The backward barrier: `val` is being stored into `table`. If `table`
    /// is already black and `val` might be white, `table` is grayed so
    /// marking looks at it again. Only active while marking.
    #[inline]
    pub fn write_barrier(&mut self, table: &Value, val: &Value) {
        if self.state != GCState::Propagate {
            return;
        }
        self.write_barrier_marking(table, val);
    }

    /// Backward barrier for storing `(key, val)` into `table`: either a
    /// collectible key or a collectible value can require graying a black table.
    #[inline]
    pub fn write_barrier_kv(&mut self, table: &Value, key: &Value, val: &Value) {
        if self.state != GCState::Propagate {
            return;
        }
        self.write_barrier_marking(table, key);
        self.write_barrier_marking(table, val);
    }

    fn write_barrier_marking(&mut self, table: &Value, val: &Value) {
        if !(val.is_table() || val.is_buffer() || val.is_closure()) {
            return;
        }
        let Some(t_ptr) = table.table_ptr() else {
            return;
        };
        let epoch = self.epoch;
        // A closure is not a tracked object, so whatever its upvalues hold
        // might be white: treat it as white.
        let needs_gray = val.is_closure() || self.is_value_white(val);
        if needs_gray
            && let Some((_, header)) = self.tables.get_mut(&t_ptr)
            && header.shade(epoch) == GcColor::Black
        {
            header.color = GcColor::Gray;
            self.gray_stack.push(t_ptr);
        }
    }

    /// The forward barrier, for a value stored somewhere with no object of
    /// its own to gray (the cell of a closed upvalue): the value itself is
    /// marked.
    #[inline]
    pub fn barrier_value(&mut self, val: &Value) {
        if self.state != GCState::Propagate {
            return;
        }
        if !(val.is_table() || val.is_buffer() || val.is_closure()) {
            return;
        }
        // A table made since marking started is still in `young`, where
        // marking cannot see it.
        self.cycle_dropped += self.drain_young();
        self.mark_value(val);
    }

    fn is_value_white(&self, val: &Value) -> bool {
        let epoch = self.epoch;
        if let Some(t_ptr) = val.table_ptr() {
            return match self.tables.get(&t_ptr) {
                Some((_, header)) => header.shade(epoch) == GcColor::White,
                // Still in `young`: white once promoted.
                None => true,
            };
        }
        if let ValueView::Buffer(b) = val.view() {
            return match self.buffers.get(&b.as_ptr()) {
                Some((_, header)) => header.shade(epoch) == GcColor::White,
                None => true,
            };
        }
        false
    }

    // ---- marking -------------------------------------------------------------------

    pub fn mark_value(&mut self, val: &Value) {
        let epoch = self.epoch;
        match val.view() {
            ValueView::Table(t_rc) => {
                let t_ptr = t_rc.as_ptr();
                if let Some((_, header)) = self.tables.get_mut(&t_ptr)
                    && header.shade(epoch) == GcColor::White
                {
                    header.paint(epoch, GcColor::Gray);
                    self.gray_stack.push(t_ptr);
                }
            }
            ValueView::Buffer(b_rc) => {
                let b_ptr = b_rc.as_ptr();
                if let Some((_, header)) = self.buffers.get_mut(&b_ptr)
                    && header.shade(epoch) == GcColor::White
                {
                    header.paint(epoch, GcColor::Black);
                }
            }
            ValueView::Closure(c) => {
                let c_rc = c.to_rc();
                self.mark_closure(&c_rc);
            }
            _ => {}
        }
    }

    /// Marks a closure's closed upvalues directly from a root `Rc<VmClosure>`.
    pub fn mark_closure_rc(&mut self, root: &Rc<VmClosure>) {
        self.mark_closure(root);
    }

    /// Marks what a closure's closed upvalues hold. An open upvalue's value
    /// is a register on the stack, which is already a root. Closures are not
    /// tracked (refcounting frees them), so nothing records that one was
    /// visited: a closure can reach itself through its upvalues (a recursive
    /// local function whose scope has returned), and two can reach each
    /// other. The walk therefore remembers the closures it entered and uses
    /// an explicit stack, so neither a cycle nor a long chain recurses.
    fn mark_closure(&mut self, root: &Rc<VmClosure>) {
        if root.upvalues.iter().all(|upval| upval.is_open()) {
            return;
        }
        let mut entered: FxHashSet<*const VmClosure> = FxHashSet::default();
        let mut pending = vec![Rc::clone(root)];
        while let Some(closure) = pending.pop() {
            if !entered.insert(Rc::as_ptr(&closure)) {
                continue;
            }
            for upval in &closure.upvalues {
                if upval.is_open() {
                    continue;
                }
                let value = upval.get_closed();
                if let Ok(inner) = value.into_closure() {
                    pending.push(inner);
                } else {
                    upval.with_closed(|v| self.mark_value(v));
                }
            }
        }
    }

    /// Promotes the young tables so marking can see them.
    pub fn sync_young(&mut self) {
        self.cycle_dropped += self.drain_young();
    }

    /// Starts a cycle: promotes the young tables (so marking can see them)
    /// and resets the per-cycle lists. The caller then marks the roots with
    /// `mark_value` / `mark_root_values` and steps with `propagate_n`.
    pub fn begin_cycle(&mut self) {
        self.cycle_dropped += self.drain_young();
        self.gray_stack.clear();
        self.weak_marked.clear();
        self.co_marked.clear();
        self.retry_gray.clear();
        self.scan_white.clear();
        self.scan_cursor = 0;
        self.pending_doomed_upvals.clear();
        self.alloc_debt = 0;
        self.state = GCState::Propagate;
    }

    /// Marks the stack and the globals.
    pub fn mark_root_values(&mut self, stack: &[Value], globals: &Globals) {
        for val in stack {
            self.mark_value(val);
        }
        for val in globals.values() {
            self.mark_value(val);
        }
    }

    /// Gives up a cycle that has not reached its sweep, as if it had never
    /// started: bumping the epoch makes everything it painted white again.
    pub fn abort_cycle(&mut self) {
        if !matches!(self.state, GCState::Propagate | GCState::Scan) {
            return;
        }
        self.epoch += 1;
        self.gray_stack.clear();
        self.weak_marked.clear();
        self.co_marked.clear();
        self.retry_gray.clear();
        self.scan_white.clear();
        self.scan_cursor = 0;
        self.pending_doomed_upvals.clear();
        self.state = GCState::Pause;
    }

    /// Traverses gray tables until `budget` slots of work are spent (at
    /// least one table, if any is gray); returns true when the gray stack is
    /// empty. Unbounded callers pass `usize::MAX`.
    pub fn propagate_n(&mut self, budget: usize) -> bool {
        // Tables made since the last slice must be visible to marking.
        self.cycle_dropped += self.drain_young();
        let mut spent = 0;
        while spent < budget {
            let Some(t_ptr) = self.gray_stack.pop() else {
                break;
            };
            spent += self.traverse(t_ptr);
        }
        self.gray_stack.is_empty()
    }

    /// Drains the gray stack completely (see `propagate_n`).
    pub fn propagate_all(&mut self) {
        while !self.propagate_n(usize::MAX) {}
    }

    /// Blackens one gray table and grays what it holds. Returns the work it
    /// took, in slots.
    fn traverse(&mut self, t_ptr: *const RefCell<VmTable>) -> usize {
        let epoch = self.epoch;
        let rc = match self.tables.get_mut(&t_ptr) {
            Some((weak_rc, header)) => {
                header.paint(epoch, GcColor::Black);
                weak_rc.upgrade()
            }
            None => None,
        };
        let Some(rc) = rc else {
            return 1;
        };
        let Ok(tbl) = rc.try_borrow() else {
            // Something is writing to it right now; look again in the
            // atomic phase.
            if let Some((_, header)) = self.tables.get_mut(&t_ptr) {
                header.paint(epoch, GcColor::Gray);
            }
            self.retry_gray.push(t_ptr);
            return TABLE_BASE_COST;
        };
        let mut cost = TABLE_BASE_COST + tbl.array.len() + tbl.fields.len();
        // Weak tables do not mark their weak keys/values: entries
        // only reachable through weak links die at sweep.
        let weak_v = tbl.metatable.is_some() && table_weak_values(&rc);
        let weak_k = tbl.metatable.is_some() && table_weak_keys(&rc);
        if weak_v || weak_k {
            self.weak_marked.push(t_ptr);
        }
        for val in &tbl.array {
            if !(weak_v && is_collectible(val)) {
                self.mark_value(val);
            }
        }
        for val in tbl.fields.values() {
            if !(weak_v && is_collectible(val)) {
                self.mark_value(val);
            }
        }
        if let Some(general) = &tbl.general {
            cost += general.len();
            for (key, val) in general.values() {
                if !(weak_k && is_collectible(key)) {
                    self.mark_value(key);
                }
                if !(weak_v && is_collectible(val)) {
                    self.mark_value(val);
                }
            }
        }
        if let Some(co) = &tbl.co_state {
            self.co_marked.push(t_ptr);
            if let Ok(state) = co.try_borrow() {
                cost += state.stack.len() + state.frames.len() + state.open_upvalues.len();
                self.mark_value(&state.func);
                for val in &state.stack {
                    self.mark_value(val);
                }
                for val in &state.yield_values {
                    self.mark_value(val);
                }
                for frame in &state.frames {
                    self.mark_closure(&frame.closure);
                    for val in frame.varargs() {
                        self.mark_value(val);
                    }
                }
                for (_, upval) in &state.open_upvalues {
                    if !upval.is_open() {
                        let val = upval.get_closed();
                        self.mark_value(&val);
                    }
                }
            }
        }
        if let Some(mt) = &tbl.metatable {
            let mt_ptr = Rc::as_ptr(mt);
            if let Some((_, header)) = self.tables.get_mut(&mt_ptr)
                && header.shade(epoch) == GcColor::White
            {
                header.paint(epoch, GcColor::Gray);
                self.gray_stack.push(mt_ptr);
            }
        }
        cost
    }

    /// Ends marking. `remark` marks the roots again (the program has run
    /// since they were first marked); the tables that can change without a
    /// barrier are traversed again; then the gray stack is drained. The
    /// program must not run in between. Afterwards the state is `Scan`.
    pub fn finish_mark(&mut self, remark: impl FnOnce(&mut Self)) {
        let epoch = self.epoch;
        self.cycle_dropped += self.drain_young();
        remark(self);
        let mut again = std::mem::take(&mut self.co_marked);
        again.append(&mut self.retry_gray);
        again.sort_unstable();
        again.dedup();
        for ptr in again {
            if let Some((_, header)) = self.tables.get_mut(&ptr)
                && header.shade(epoch) != GcColor::White
            {
                header.paint(epoch, GcColor::Gray);
                self.gray_stack.push(ptr);
            }
        }
        self.propagate_all();
        // A table that was still borrowed this time stays unvisited; the
        // reference counts spare whatever it alone holds.
        self.retry_gray.clear();
        self.scan_cursor = self.tables.len();
        self.scan_white.clear();
        self.state = GCState::Scan;
    }

    /// Walks up to `budget` tracked tables looking for the unmarked ones,
    /// dropping those refcounting already freed. Returns true when every
    /// table has been seen. Tables the program makes meanwhile are not
    /// candidates: they were born after marking.
    pub fn scan_slice(&mut self, budget: usize) -> bool {
        let epoch = self.epoch;
        let mut remaining = budget;
        while remaining > 0 && self.scan_cursor > 0 {
            remaining -= 1;
            self.scan_cursor -= 1;
            let i = self.scan_cursor;
            let Some(slot) = self.tables.slots.get(i) else {
                continue;
            };
            let (weak_rc, header) = &slot.entry;
            let white = header.shade(epoch) == GcColor::White;
            let size = header.size;
            let ptr = slot.ptr;
            let rc = if white {
                weak_rc.upgrade()
            } else if weak_rc.strong_count() > 0 {
                continue;
            } else {
                None
            };
            match rc {
                Some(rc) => {
                    self.scan_white.insert(ptr, rc);
                }
                None => {
                    self.cycle_dropped += size;
                    self.tables.remove_at(i);
                }
            }
        }
        self.scan_cursor == 0
    }

    /// Mark + propagate + identify + extract. Leaves colors and contents
    /// untouched (except marking); clearing, pruning and flips happen in
    /// `sweep_finish` after the driver settles finalizers. A cycle already
    /// under way is dropped and started over.
    pub fn collect_plan(&mut self, stack: &[Value], globals: &Globals) -> SweepPlan {
        self.collect_plan_with_roots(stack, globals, |_| {})
    }

    /// Like [`Self::collect_plan`], letting the VM mark additional roots
    /// (frames, modules, hooks, tasks) after the stack and globals.
    pub fn collect_plan_with_roots(
        &mut self,
        stack: &[Value],
        globals: &Globals,
        mark_extra: impl FnOnce(&mut Self),
    ) -> SweepPlan {
        self.abort_cycle();
        self.begin_cycle();
        self.mark_root_values(stack, globals);
        mark_extra(self);
        self.finish_mark(|_| {});
        while !self.scan_slice(usize::MAX) {}
        self.build_plan()
    }

    // ---- pacing --------------------------------------------------------------------

    /// True when the program should take a collection step now: a cycle is
    /// running and enough was allocated since the last step, or none is and
    /// the heap reached the threshold.
    #[inline]
    pub fn step_due(&self) -> bool {
        if !self.is_running {
            return false;
        }
        match self.state {
            GCState::Pause => self.bytes_allocated >= self.threshold,
            _ => self.alloc_debt >= self.step_bytes,
        }
    }

    /// The work, in slots, that `bytes` of allocation pays for.
    pub fn work_for(&self, bytes: usize) -> usize {
        (bytes.saturating_mul(self.step_multiplier) / 100 / 4).max(TABLE_BASE_COST)
    }

    /// Takes the allocation debt and returns the work it pays for, at least
    /// that of one step.
    pub fn take_step_work(&mut self) -> usize {
        let debt = std::mem::take(&mut self.alloc_debt).max(self.step_bytes);
        self.work_for(debt)
    }

    /// Partitions `white_tables` into unreachable garbage, optional finalizer
    /// targets, and objects spared by external `Rc` holders (directly or
    /// transitively across tables, closures, and shared closed upvalues).
    fn partition_white(
        &self,
        white_tables: &FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
        queue_finalizers: bool,
    ) -> WhitePartition {
        let epoch = self.epoch;
        let mut table_internal: FxHashMap<*const RefCell<VmTable>, usize> = FxHashMap::default();
        let mut white_closures: FxHashMap<*const VmClosure, (Rc<VmClosure>, usize)> =
            FxHashMap::default();
        let mut white_upvals: FxHashMap<*const Upvalue, (Rc<Upvalue>, usize)> =
            FxHashMap::default();
        let mut force_spared_tables: FxHashSet<*const RefCell<VmTable>> = FxHashSet::default();
        let mut closure_queue: Vec<Rc<VmClosure>> = Vec::new();
        let mut upval_queue: Vec<Rc<Upvalue>> = Vec::new();

        fn note_closure_rc(
            rc: Rc<VmClosure>,
            white_closures: &mut FxHashMap<*const VmClosure, (Rc<VmClosure>, usize)>,
            closure_queue: &mut Vec<Rc<VmClosure>>,
        ) {
            let ptr = Rc::as_ptr(&rc);
            match white_closures.get_mut(&ptr) {
                Some((_, count)) => *count += 1,
                None => {
                    closure_queue.push(Rc::clone(&rc));
                    white_closures.insert(ptr, (rc, 1));
                }
            }
        }

        fn note_upval_rc(
            rc: Rc<Upvalue>,
            white_upvals: &mut FxHashMap<*const Upvalue, (Rc<Upvalue>, usize)>,
            upval_queue: &mut Vec<Rc<Upvalue>>,
        ) {
            let ptr = Rc::as_ptr(&rc);
            match white_upvals.get_mut(&ptr) {
                Some((_, count)) => *count += 1,
                None => {
                    upval_queue.push(Rc::clone(&rc));
                    white_upvals.insert(ptr, (rc, 1));
                }
            }
        }

        fn note_white_val(
            val: &Value,
            white_tables: &FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
            table_internal: &mut FxHashMap<*const RefCell<VmTable>, usize>,
            white_closures: &mut FxHashMap<*const VmClosure, (Rc<VmClosure>, usize)>,
            closure_queue: &mut Vec<Rc<VmClosure>>,
        ) {
            match val.view() {
                ValueView::Table(t) => {
                    let target_ptr = t.as_ptr();
                    if white_tables.contains_key(&target_ptr) {
                        *table_internal.entry(target_ptr).or_insert(0) += 1;
                    }
                }
                ValueView::Closure(c) => {
                    let ptr = c.as_ptr();
                    match white_closures.get_mut(&ptr) {
                        Some((_, count)) => *count += 1,
                        None => {
                            let rc = c.to_rc();
                            closure_queue.push(rc.clone());
                            white_closures.insert(ptr, (rc, 1));
                        }
                    }
                }
                _ => {}
            }
        }

        for (&t_ptr, rc) in white_tables {
            let Ok(tbl) = rc.try_borrow() else {
                force_spared_tables.insert(t_ptr);
                continue;
            };
            for val in &tbl.array {
                note_white_val(
                    val,
                    white_tables,
                    &mut table_internal,
                    &mut white_closures,
                    &mut closure_queue,
                );
            }
            for val in tbl.fields.values() {
                note_white_val(
                    val,
                    white_tables,
                    &mut table_internal,
                    &mut white_closures,
                    &mut closure_queue,
                );
            }
            for (key, val) in tbl.general.iter().flat_map(|g| g.values()) {
                note_white_val(
                    key,
                    white_tables,
                    &mut table_internal,
                    &mut white_closures,
                    &mut closure_queue,
                );
                note_white_val(
                    val,
                    white_tables,
                    &mut table_internal,
                    &mut white_closures,
                    &mut closure_queue,
                );
            }
            if let Some(mt) = &tbl.metatable {
                let target_ptr = Rc::as_ptr(mt);
                if white_tables.contains_key(&target_ptr) {
                    *table_internal.entry(target_ptr).or_insert(0) += 1;
                }
            }
            if let Some(co) = &tbl.co_state {
                if Rc::strong_count(co) > 1 {
                    force_spared_tables.insert(t_ptr);
                } else if let Ok(state) = co.try_borrow() {
                    note_white_val(
                        &state.func,
                        white_tables,
                        &mut table_internal,
                        &mut white_closures,
                        &mut closure_queue,
                    );
                    for val in &state.stack {
                        note_white_val(
                            val,
                            white_tables,
                            &mut table_internal,
                            &mut white_closures,
                            &mut closure_queue,
                        );
                    }
                    for val in &state.yield_values {
                        note_white_val(
                            val,
                            white_tables,
                            &mut table_internal,
                            &mut white_closures,
                            &mut closure_queue,
                        );
                    }
                    for frame in &state.frames {
                        note_closure_rc(
                            Rc::clone(&frame.closure),
                            &mut white_closures,
                            &mut closure_queue,
                        );
                        for val in frame.varargs() {
                            note_white_val(
                                val,
                                white_tables,
                                &mut table_internal,
                                &mut white_closures,
                                &mut closure_queue,
                            );
                        }
                    }
                    for (_, uv) in &state.open_upvalues {
                        if !uv.is_open() {
                            note_upval_rc(Rc::clone(uv), &mut white_upvals, &mut upval_queue);
                        }
                    }
                } else {
                    force_spared_tables.insert(t_ptr);
                }
            }
        }

        // Transitively discover closures and closed upvalues reachable from
        // `white_tables`, tracking internal reference counts for all three
        // node kinds (tables, closures, closed upvalues) so shared closed
        // upvalues with any external/live closure holder are always detected.
        while !closure_queue.is_empty() || !upval_queue.is_empty() {
            while let Some(closure) = closure_queue.pop() {
                for uv in &closure.upvalues {
                    if !uv.is_open() {
                        note_upval_rc(Rc::clone(uv), &mut white_upvals, &mut upval_queue);
                    }
                }
            }
            while let Some(uv) = upval_queue.pop() {
                uv.with_closed(|val| {
                    note_white_val(
                        val,
                        white_tables,
                        &mut table_internal,
                        &mut white_closures,
                        &mut closure_queue,
                    );
                });
            }
        }

        // Live-but-weak holders: their weak entries are unmarked by design,
        // so without this their targets would look externally held.
        {
            let mut weak_holders = self.weak_marked.clone();
            weak_holders.sort_unstable();
            weak_holders.dedup();
            for ptr in weak_holders {
                let Some((weak_rc, header)) = self.tables.get(&ptr) else {
                    continue;
                };
                if header.shade(epoch) != GcColor::Black {
                    continue;
                }
                let Some(rc) = weak_rc.upgrade() else {
                    continue;
                };
                if !rc.try_borrow().is_ok_and(|t| t.metatable.is_some()) {
                    continue;
                }
                let weak_v = table_weak_values(&rc);
                let weak_k = table_weak_keys(&rc);
                if !weak_v && !weak_k {
                    continue;
                }
                let Ok(tbl) = rc.try_borrow() else {
                    continue;
                };
                if weak_v {
                    for val in tbl.array.iter().chain(tbl.fields.values()) {
                        if let Some(target_ptr) = val.table_ptr()
                            && white_tables.contains_key(&target_ptr)
                        {
                            *table_internal.entry(target_ptr).or_insert(0) += 1;
                        }
                    }
                }
                if let Some(general) = &tbl.general {
                    for (key, val) in general.values() {
                        if weak_k
                            && let Some(target_ptr) = key.table_ptr()
                            && white_tables.contains_key(&target_ptr)
                        {
                            *table_internal.entry(target_ptr).or_insert(0) += 1;
                        }
                        if weak_v
                            && let Some(target_ptr) = val.table_ptr()
                            && white_tables.contains_key(&target_ptr)
                        {
                            *table_internal.entry(target_ptr).or_insert(0) += 1;
                        }
                    }
                }
            }
        }

        // Seed externally held nodes across tables, closures, and closed
        // upvalues, then propagate sparing transitively through all three.
        let mut spared = SpareState::default();
        for (&ptr, rc) in white_tables {
            // Subtract the `white_tables` holder itself.
            let strong = Rc::strong_count(rc) - 1;
            let pinned = usize::from(self.pinned.contains_key(&ptr));
            let internal = table_internal.get(&ptr).copied().unwrap_or(0);
            let must_spare = force_spared_tables.contains(&ptr)
                || strong > pinned + internal
                || (!queue_finalizers
                    && !self.tables.get(&ptr).is_some_and(|(_, h)| h.finalized)
                    && gc_handler(rc).is_some());
            if must_spare && spared.tables.insert(ptr) {
                spared.table_frontier.push(Rc::clone(rc));
            }
        }
        for (&ptr, (rc, internal)) in &white_closures {
            let strong = Rc::strong_count(rc) - 1;
            if strong > *internal && spared.closures.insert(ptr) {
                spared.closure_frontier.push(Rc::clone(rc));
            }
        }
        for (&ptr, (rc, internal)) in &white_upvals {
            let strong = Rc::strong_count(rc) - 1;
            if strong > *internal && spared.upvals.insert(ptr) {
                spared.upval_frontier.push(Rc::clone(rc));
            }
        }

        let mut queue: Vec<(Rc<RefCell<VmTable>>, Value)> = Vec::new();
        let mut queued: FxHashSet<*const RefCell<VmTable>> = FxHashSet::default();
        spared.propagate(white_tables, &queued);
        if queue_finalizers {
            for (&ptr, rc) in white_tables {
                if spared.tables.contains(&ptr)
                    || self.tables.get(&ptr).is_some_and(|(_, h)| h.finalized)
                {
                    continue;
                }
                if let Some(handler) = gc_handler(rc) {
                    queue.push((rc.clone(), handler));
                    queued.insert(ptr);
                    spared.table_frontier.push(rc.clone());
                }
            }
            if !spared.table_frontier.is_empty() {
                spared.propagate(white_tables, &queued);
            }
        }

        let plain: Vec<Rc<RefCell<VmTable>>> = white_tables
            .iter()
            .filter(|(ptr, _)| !spared.tables.contains(*ptr) && !queued.contains(*ptr))
            .map(|(_, rc)| rc.clone())
            .collect();
        let doomed_upvals: Vec<(Rc<Upvalue>, usize)> = white_upvals
            .into_iter()
            .filter(|(ptr, _)| !spared.upvals.contains(ptr))
            .map(|(_, entry)| entry)
            .collect();

        WhitePartition {
            plain,
            queue,
            doomed_upvals,
        }
    }

    /// Decides, once the scan is done, which of the unmarked tables are
    /// garbage, which must run a finalizer, and which something outside
    /// the heap still holds.
    pub fn build_plan(&mut self) -> SweepPlan {
        let epoch = self.epoch;
        let dropped = std::mem::take(&mut self.cycle_dropped);
        let white_tables = std::mem::take(&mut self.scan_white);
        if white_tables.is_empty() {
            return SweepPlan {
                plain: Vec::new(),
                dropped,
                queue: Vec::new(),
                candidates: FxHashMap::default(),
            };
        }

        let WhitePartition {
            plain,
            mut queue,
            doomed_upvals,
        } = self.partition_white(&white_tables, true);

        if queue.is_empty() {
            self.pending_doomed_upvals = doomed_upvals;
            return SweepPlan {
                plain,
                dropped,
                queue: Vec::new(),
                candidates: FxHashMap::default(),
            };
        }

        // Newest finalizers first (Lua: reverse chronological order).
        queue.sort_by_key(|(rc, _)| {
            std::cmp::Reverse(
                self.tables
                    .get(&Rc::as_ptr(rc))
                    .map(|(_, h)| h.alloc_id)
                    .unwrap_or(0),
            )
        });
        // Mark queued tables black so a nested collection (e.g. triggered
        // from inside a finalizer) sees them as live instead of re-queuing.
        for (rc, _) in &queue {
            if let Some((_, header)) = self.tables.get_mut(&Rc::as_ptr(rc)) {
                header.paint(epoch, GcColor::Black);
            }
        }

        // Defer dead-set extraction until every queued finalizer has run so
        // resurrections and edge mutations are evaluated against fresh counts.
        self.pending_doomed_upvals.clear();
        SweepPlan {
            plain: Vec::new(),
            dropped,
            queue,
            candidates: white_tables,
        }
    }

    /// Recomputes the truly unreachable subset of `candidates` after every
    /// queued `__gc` finalizer has finished running and its temporary handle
    /// has been dropped. Any table resurrected directly, transitively, or via
    /// a weak table, closure, or upvalue survives completely intact.
    pub fn settle_candidates(
        &mut self,
        candidates: FxHashMap<*const RefCell<VmTable>, Rc<RefCell<VmTable>>>,
    ) -> Vec<Rc<RefCell<VmTable>>> {
        if candidates.is_empty() {
            self.pending_doomed_upvals.clear();
            return Vec::new();
        }
        let epoch = self.epoch;
        for &ptr in candidates.keys() {
            if let Some((_, header)) = self.tables.get_mut(&ptr) {
                header.whiten(epoch);
            }
        }
        let WhitePartition {
            plain,
            doomed_upvals,
            ..
        } = self.partition_white(&candidates, false);
        self.pending_doomed_upvals = doomed_upvals;
        plain
    }

    /// Drops dead entries from a surviving weak table. Array slots become nil
    /// rather than being removed, so later indices keep their positions.
    fn prune_weak_table(
        tbl: &mut VmTable,
        weak_k: bool,
        weak_v: bool,
        doomed_tables: &FxHashSet<*const RefCell<VmTable>>,
        doomed_buffers: &FxHashSet<*const RefCell<VmBuffer>>,
    ) {
        let dead = |v: &Value| match v.view() {
            ValueView::Table(t) => doomed_tables.contains(&t.as_ptr()),
            ValueView::Buffer(b) => doomed_buffers.contains(&b.as_ptr()),
            _ => false,
        };
        if weak_v {
            for slot in tbl.array.iter_mut() {
                if dead(slot) {
                    *slot = Value::NIL;
                }
            }
            while tbl.array.last().is_some_and(|v| v.is_nil()) {
                tbl.array.pop();
            }
            tbl.fields.retain(|_, v| !dead(v));
        }
        if let Some(general) = &mut tbl.general {
            general.retain(|_, (k, v)| !(weak_k && dead(k)) && !(weak_v && dead(v)));
            if general.is_empty() {
                tbl.general = None;
            }
        }
    }

    /// Stages a sweep: snapshots buffer decisions, prunes surviving BLACK weak
    /// tables immediately while doomed objects are still allocated (preventing
    /// ABA address reuse across incremental slices), breaks doomed closure
    /// cycles, and parks table/buffer cleanup in cursor fields.
    pub fn sweep_begin(
        &mut self,
        plain: Vec<Rc<RefCell<VmTable>>>,
        dropped: usize,
        settled_cleared: Vec<*const RefCell<VmTable>>,
        settled_freed: usize,
    ) {
        self.nursery_reaps_since_cycle = 0;
        self.bytes_allocated = self.bytes_allocated.saturating_sub(dropped);
        let mut doomed_tables: FxHashSet<*const RefCell<VmTable>> = FxHashSet::default();
        for ptr in settled_cleared {
            doomed_tables.insert(ptr);
        }
        for rc in &plain {
            doomed_tables.insert(Rc::as_ptr(rc));
        }

        // Weak survivors to prune before any doomed object is dropped: the
        // weak tables marking traversed that are still black.
        let epoch = self.epoch;
        let mut weak_ptrs = std::mem::take(&mut self.weak_marked);
        weak_ptrs.sort_unstable();
        weak_ptrs.dedup();
        let weak_black: Vec<(Rc<RefCell<VmTable>>, bool, bool)> = weak_ptrs
            .into_iter()
            .filter_map(|ptr| {
                let (weak_rc, header) = self.tables.get(&ptr)?;
                if header.shade(epoch) != GcColor::Black {
                    return None;
                }
                let rc = weak_rc.upgrade()?;
                rc.borrow().metatable.as_ref()?;
                let wk = table_weak_keys(&rc);
                let wv = table_weak_values(&rc);
                (wk || wv).then_some((rc, wk, wv))
            })
            .collect();

        // Count buffer references held solely by live weak tables so buffers
        // in 0, 1, or N weak tables are decided accurately without `> 2`.
        let mut weak_buf_refs: FxHashMap<*const RefCell<VmBuffer>, usize> = FxHashMap::default();
        for (rc, wk, wv) in &weak_black {
            let tbl = rc.borrow();
            if *wv {
                for val in tbl.array.iter().chain(tbl.fields.values()) {
                    if let ValueView::Buffer(b) = val.view() {
                        *weak_buf_refs.entry(b.as_ptr()).or_insert(0) += 1;
                    }
                }
            }
            if let Some(general) = &tbl.general {
                for (k, v) in general.values() {
                    if *wk && let ValueView::Buffer(b) = k.view() {
                        *weak_buf_refs.entry(b.as_ptr()).or_insert(0) += 1;
                    }
                    if *wv && let ValueView::Buffer(b) = v.view() {
                        *weak_buf_refs.entry(b.as_ptr()).or_insert(0) += 1;
                    }
                }
            }
        }

        let mut doomed_buffers: FxHashSet<*const RefCell<VmBuffer>> = FxHashSet::default();
        let mut to_remove_buffers = Vec::new();
        for (&ptr, (weak_buf, header)) in self.buffers.iter() {
            if header.shade(epoch) == GcColor::White {
                match weak_buf.upgrade() {
                    Some(rc) => {
                        let strong = Rc::strong_count(&rc) - 1;
                        let weak_refs = weak_buf_refs.get(&ptr).copied().unwrap_or(0);
                        if strong <= weak_refs {
                            doomed_buffers.insert(ptr);
                            to_remove_buffers.push(ptr);
                        }
                    }
                    None => {
                        to_remove_buffers.push(ptr);
                    }
                }
            }
        }

        // Prune weak tables now while all doomed tables and buffers are still
        // pinned in `plain` / `self.buffers`, preventing ABA pointer reuse.
        for (rc, wk, wv) in weak_black {
            Self::prune_weak_table(
                &mut rc.borrow_mut(),
                wk,
                wv,
                &doomed_tables,
                &doomed_buffers,
            );
        }

        // Break closed-upvalue cycles only for doomed upvalues with no
        // external live holder.
        let doomed_upvals = std::mem::take(&mut self.pending_doomed_upvals);
        for (uv, expected) in doomed_upvals {
            if !uv.is_open() && Rc::strong_count(&uv).saturating_sub(1) <= expected {
                uv.set_closed(Value::NIL);
            }
        }

        self.sweep_plain = plain;
        self.sweep_buf_remove = to_remove_buffers;
        self.sweep_freed = settled_freed + dropped;
        self.sweeping = true;
        self.state = GCState::Sweep;
    }

    /// Performs up to `budget` units of staged sweep work (one cleared
    /// table or removed buffer entry each) and returns true when the sweep
    /// is fully done (colors flipped, threshold recomputed).
    pub fn sweep_slice(&mut self, budget: usize) -> bool {
        if !self.sweeping {
            return true;
        }
        let mut remaining = budget;
        while remaining > 0 {
            if let Some(rc) = self.sweep_plain.pop() {
                let ptr = Rc::as_ptr(&rc);
                if let Some((_, header)) = self.tables.remove(&ptr) {
                    self.sweep_freed += header.size;
                    self.bytes_allocated = self.bytes_allocated.saturating_sub(header.size);
                }
                let cleared = {
                    let mut tbl = rc.borrow_mut();
                    (
                        std::mem::take(&mut tbl.array),
                        std::mem::take(&mut tbl.fields),
                        tbl.general.take(),
                        tbl.metatable.take(),
                        tbl.co_state.take(),
                    )
                };
                drop(cleared);
                if !self.pinned.is_empty() {
                    self.pinned.remove(&ptr);
                }
                remaining -= 1;
                continue;
            }
            if let Some(ptr) = self.sweep_buf_remove.pop() {
                if let Some((_, header)) = self.buffers.remove(&ptr) {
                    self.sweep_freed += header.size;
                    self.bytes_allocated = self.bytes_allocated.saturating_sub(header.size);
                }
                remaining -= 1;
                continue;
            }
            break;
        }
        if !self.sweep_plain.is_empty() || !self.sweep_buf_remove.is_empty() {
            return false;
        }
        // Everything marked this cycle turns white at once: no header is
        // touched, the epoch moves on.
        self.epoch += 1;
        self.last_freed = self.sweep_freed;
        self.sweep_freed = 0;
        self.state = GCState::Pause;
        self.threshold =
            (self.bytes_allocated.saturating_mul(self.pause_multiplier) / 100).max(1024 * 1024);
        self.sweeping = false;
        true
    }

    /// Checks the tricolor invariant: no black table refers to a white one
    /// (weak references excepted). Holds whenever the program is stopped
    /// between slices of marking, if every store ran its barrier; for tests.
    pub fn verify_tricolor(&self) -> Result<(), String> {
        let epoch = self.epoch;
        let white = |val: &Value| {
            val.table_ptr()
                .and_then(|p| self.tables.get(&p))
                .is_some_and(|(_, h)| h.shade(epoch) == GcColor::White)
        };
        for (weak_rc, header) in self.tables.values() {
            if header.shade(epoch) != GcColor::Black {
                continue;
            }
            let Some(rc) = weak_rc.upgrade() else {
                continue;
            };
            let Ok(tbl) = rc.try_borrow() else {
                continue;
            };
            let weak_v = tbl.metatable.is_some() && table_weak_values(&rc);
            let weak_k = tbl.metatable.is_some() && table_weak_keys(&rc);
            let mut bad = tbl
                .array
                .iter()
                .chain(tbl.fields.values())
                .any(|v| !weak_v && white(v));
            if let Some(general) = &tbl.general {
                bad |= general
                    .values()
                    .any(|(k, v)| (!weak_k && white(k)) || (!weak_v && white(v)));
            }
            if let Some(mt) = &tbl.metatable
                && let Some((_, h)) = self.tables.get(&Rc::as_ptr(mt))
                && h.shade(epoch) == GcColor::White
            {
                bad = true;
            }
            if bad {
                return Err("a black table refers to a white one".to_string());
            }
        }
        Ok(())
    }

    pub fn sweep_finish(
        &mut self,
        plain: Vec<Rc<RefCell<VmTable>>>,
        dropped: usize,
        settled_cleared: Vec<*const RefCell<VmTable>>,
        settled_freed: usize,
    ) {
        self.sweep_begin(plain, dropped, settled_cleared, settled_freed);
        while !self.sweep_slice(usize::MAX) {}
    }

    pub fn should_collect(&self) -> bool {
        self.is_running && self.bytes_allocated >= self.threshold
    }

    pub fn stop(&mut self) {
        self.is_running = false;
    }

    pub fn restart(&mut self) {
        self.is_running = true;
    }

    pub fn count_kb(&self) -> f64 {
        self.bytes_allocated as f64 / 1024.0
    }

    pub fn record_alloc(&mut self, bytes: usize) {
        self.bytes_allocated += bytes;
        self.total_allocations += 1;
    }

    pub fn record_free(&mut self, bytes: usize) {
        self.bytes_allocated = self.bytes_allocated.saturating_sub(bytes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vm::value::{Value, VmTable};
    use std::cell::RefCell;

    fn tracked(gc: &GcTracker) -> usize {
        gc.tables.len() + gc.young.len()
    }
    use std::rc::Rc;

    /// Full collection for tests without finalizers: plan, assert nothing
    /// needs a finalizer, finish. Returns bytes freed.
    fn collect_all(gc: &mut GcTracker, stack: &[Value], globals: &Globals) -> usize {
        let plan = gc.collect_plan(stack, globals);
        assert!(plan.queue.is_empty(), "unit tests use no finalizers");
        let SweepPlan { plain, dropped, .. } = plan;
        gc.sweep_finish(plain, dropped, Vec::new(), 0);
        gc.last_freed
    }

    #[test]
    fn test_gc_self_reference() {
        let mut gc = GcTracker::new();
        let stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        let rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&rc);
        rc.borrow_mut().set_str("self", Value::table(rc.clone()));

        assert_eq!(tracked(&gc), 1);
        drop(rc);

        let freed = collect_all(&mut gc, &stack, &globals);
        assert!(freed > 0);
        assert_eq!(tracked(&gc), 0);
    }

    #[test]
    fn test_gc_cross_reference() {
        let mut gc = GcTracker::new();
        let stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        let a = Rc::new(RefCell::new(VmTable::new()));
        let b = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&a);
        gc.register_table(&b);

        a.borrow_mut().set_str("other", Value::table(b.clone()));
        b.borrow_mut().set_str("other", Value::table(a.clone()));

        assert_eq!(tracked(&gc), 2);
        drop(a);
        drop(b);

        let freed = collect_all(&mut gc, &stack, &globals);
        assert!(freed > 0);
        assert_eq!(tracked(&gc), 0);
    }

    #[test]
    fn test_gc_3_cycle() {
        let mut gc = GcTracker::new();
        let stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        let a = Rc::new(RefCell::new(VmTable::new()));
        let b = Rc::new(RefCell::new(VmTable::new()));
        let c = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&a);
        gc.register_table(&b);
        gc.register_table(&c);

        a.borrow_mut().set_str("next", Value::table(b.clone()));
        b.borrow_mut().set_str("next", Value::table(c.clone()));
        c.borrow_mut().set_str("next", Value::table(a.clone()));

        assert_eq!(tracked(&gc), 3);
        drop(a);
        drop(b);
        drop(c);

        let freed = collect_all(&mut gc, &stack, &globals);
        assert!(freed > 0);
        assert_eq!(tracked(&gc), 0);
    }

    #[test]
    fn test_gc_root_preservation() {
        let mut gc = GcTracker::new();
        let mut stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        let root_rc = Rc::new(RefCell::new(VmTable::new()));
        let child_rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&root_rc);
        gc.register_table(&child_rc);

        root_rc
            .borrow_mut()
            .set_str("child", Value::table(child_rc.clone()));
        stack.push(Value::table(root_rc.clone()));

        drop(child_rc);

        let freed = collect_all(&mut gc, &stack, &globals);
        assert_eq!(freed, 0);
        assert_eq!(tracked(&gc), 2);
    }

    #[test]
    fn test_gc_external_reference_prevents_data_corruption() {
        let mut gc = GcTracker::new();
        let stack = Vec::new(); // Not in stack
        let globals = crate::vm::hash::new_map(); // Not in globals

        // Table is held by external Rust code outside VM roots
        let external_table = Rc::new(RefCell::new(VmTable::new()));
        external_table.borrow_mut().set_str(
            "important",
            Value::from_bigint(num_bigint::BigInt::from(999)),
        );
        gc.register_table(&external_table);

        // Run collection when table is not in roots
        let freed = collect_all(&mut gc, &stack, &globals);
        assert_eq!(freed, 0);
        // Ensure the external table was NOT gutted or corrupted!
        assert!(external_table.borrow().fields.contains_key("important"));
        assert_eq!(
            external_table
                .borrow()
                .fields
                .get("important")
                .unwrap()
                .to_string(),
            "999"
        );
    }

    fn color_of(gc: &GcTracker, rc: &Rc<RefCell<VmTable>>) -> GcColor {
        let (_, header) = gc.tables.get(&Rc::as_ptr(rc)).expect("tracked table");
        header.shade(gc.epoch)
    }

    #[test]
    fn test_gc_write_barrier() {
        let mut gc = GcTracker::new();

        let parent_rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&parent_rc);
        let child_rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&child_rc);
        gc.begin_cycle();

        let p_ptr = Rc::as_ptr(&parent_rc);
        let epoch = gc.epoch;
        if let Some((_, h)) = gc.tables.get_mut(&p_ptr) {
            h.paint(epoch, GcColor::Black);
        }

        let parent_val = Value::table(parent_rc.clone());
        let child_val = Value::table(child_rc.clone());

        gc.write_barrier(&parent_val, &child_val);

        assert_eq!(color_of(&gc, &parent_rc), GcColor::Gray);
        assert_eq!(gc.gray_stack.len(), 1);
    }

    #[test]
    fn test_gc_write_barrier_is_off_outside_marking() {
        let mut gc = GcTracker::new();
        let parent_rc = Rc::new(RefCell::new(VmTable::new()));
        let child_rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&parent_rc);
        gc.register_table(&child_rc);
        gc.flush_young();
        let epoch = gc.epoch;
        let p_ptr = Rc::as_ptr(&parent_rc);
        if let Some((_, h)) = gc.tables.get_mut(&p_ptr) {
            h.paint(epoch, GcColor::Black);
        }
        gc.write_barrier(
            &Value::table(parent_rc.clone()),
            &Value::table(child_rc.clone()),
        );
        assert_eq!(color_of(&gc, &parent_rc), GcColor::Black);
        assert!(gc.gray_stack.is_empty());
    }

    /// A chain root -> t1 -> ... -> tN, rooted on the stack.
    fn build_chain(gc: &mut GcTracker, n: usize) -> (Vec<Value>, Rc<RefCell<VmTable>>) {
        let root = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&root);
        let mut prev = root.clone();
        for _ in 0..n {
            let next = Rc::new(RefCell::new(VmTable::new()));
            gc.register_table(&next);
            prev.borrow_mut()
                .set_str("next", Value::table(next.clone()));
            prev = next;
        }
        (vec![Value::table(root.clone())], root)
    }

    /// The classic barrier bug: marking has blackened the root, then the
    /// program stores a brand new table into it and drops its own reference.
    /// With the barrier the table is marked by the end; without it the
    /// collector would never see it (only the reference counts save it).
    fn mutate_during_marking(with_barrier: bool) -> (GcTracker, Rc<RefCell<VmTable>>, bool) {
        let mut gc = GcTracker::new();
        let globals = crate::vm::hash::new_map();
        let (stack, root) = build_chain(&mut gc, 50);
        gc.begin_cycle();
        gc.mark_root_values(&stack, &globals);
        assert!(!gc.propagate_n(1), "one slot of work cannot finish a chain");
        assert_eq!(color_of(&gc, &root), GcColor::Black);

        let fresh = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&fresh);
        fresh.borrow_mut().set_str("payload", Value::small_int(7));
        if with_barrier {
            gc.write_barrier(&Value::table(root.clone()), &Value::table(fresh.clone()));
        }
        root.borrow_mut()
            .set_str("fresh", Value::table(fresh.clone()));

        gc.finish_mark(|gc| gc.mark_root_values(&stack, &globals));
        let clean = gc.verify_tricolor().is_ok();
        (gc, fresh, clean)
    }

    #[test]
    fn test_gc_barrier_keeps_new_object_stored_in_black_table() {
        let (gc, fresh, clean) = mutate_during_marking(true);
        assert!(clean, "a black table points at a white one");
        assert_eq!(color_of(&gc, &fresh), GcColor::Black);
    }

    #[test]
    fn test_gc_missing_barrier_is_detected() {
        // Control: the checks above do fail when the barrier is skipped.
        let (gc, fresh, clean) = mutate_during_marking(false);
        assert!(!clean);
        assert_eq!(color_of(&gc, &fresh), GcColor::White);
    }

    #[test]
    fn test_gc_mutating_old_objects_while_marking_in_slices() {
        // Stress: between every slice of marking, point an old (probably
        // black) table at a new one and cut the old reference away. No new
        // table may be lost, and no black table may end up pointing at a
        // white one.
        let mut gc = GcTracker::new();
        let globals = crate::vm::hash::new_map();
        let (stack, root) = build_chain(&mut gc, 200);
        let mut olds: Vec<Rc<RefCell<VmTable>>> = Vec::new();
        {
            let mut cur = root.clone();
            loop {
                olds.push(cur.clone());
                let next = cur.borrow().fields.get("next").cloned();
                match next.and_then(|v| v.as_table().map(|t| t.to_rc())) {
                    Some(n) => cur = n,
                    None => break,
                }
            }
        }
        gc.begin_cycle();
        gc.mark_root_values(&stack, &globals);
        let mut news = Vec::new();
        let mut i = 0;
        while !gc.propagate_n(1) {
            // Mutate for a while only: a black holder grayed on every slice
            // would keep marking from ever finishing.
            if i < 100 {
                let holder = olds[i % olds.len()].clone();
                i += 1;
                let fresh = Rc::new(RefCell::new(VmTable::new()));
                gc.register_table(&fresh);
                gc.write_barrier(&Value::table(holder.clone()), &Value::table(fresh.clone()));
                holder
                    .borrow_mut()
                    .set_str(&format!("n{i}"), Value::table(fresh.clone()));
                news.push(Rc::downgrade(&fresh));
            }
        }
        gc.finish_mark(|gc| gc.mark_root_values(&stack, &globals));
        assert!(gc.verify_tricolor().is_ok());
        while !gc.scan_slice(3) {}
        let plan = gc.build_plan();
        assert!(plan.plain.is_empty(), "nothing here is garbage");
        let SweepPlan { plain, dropped, .. } = plan;
        gc.sweep_finish(plain, dropped, Vec::new(), 0);
        assert!(news.iter().all(|w| w.upgrade().is_some()));
        assert_eq!(news.len(), 100);
        drop(olds);
    }

    #[test]
    fn test_gc_sliced_cycle_matches_full_collection() {
        let (mut g1, s1, gl1) = build_mixed_heap();
        let full = collect_all(&mut g1, &s1, &gl1);

        let (mut g2, s2, gl2) = build_mixed_heap();
        g2.begin_cycle();
        g2.mark_root_values(&s2, &gl2);
        while !g2.propagate_n(1) {}
        g2.finish_mark(|gc| gc.mark_root_values(&s2, &gl2));
        assert_eq!(g2.state, GCState::Scan);
        while !g2.scan_slice(1) {}
        let SweepPlan { plain, dropped, .. } = g2.build_plan();
        g2.sweep_begin(plain, dropped, Vec::new(), 0);
        assert_eq!(g2.state, GCState::Sweep);
        while !g2.sweep_slice(1) {}
        assert_eq!(g2.state, GCState::Pause);
        assert_eq!(g2.last_freed, full);
        assert_eq!(tracked(&g1), tracked(&g2));
        assert_eq!(g1.bytes_allocated, g2.bytes_allocated);
    }

    #[test]
    fn test_gc_abort_restarts_cleanly() {
        let (mut gc, stack, globals) = build_mixed_heap();
        gc.begin_cycle();
        gc.mark_root_values(&stack, &globals);
        assert!(!gc.propagate_n(1));
        gc.abort_cycle();
        assert_eq!(gc.state, GCState::Pause);
        assert!(gc.gray_stack.is_empty());
        let freed = collect_all(&mut gc, &stack, &globals);
        let (mut fresh, fstack, fglobals) = build_mixed_heap();
        assert_eq!(freed, collect_all(&mut fresh, &fstack, &fglobals));
        assert!(freed > 0);
    }

    #[test]
    fn test_gc_epoch_flip_whitens_everything_without_a_walk() {
        let (mut gc, stack, globals) = build_mixed_heap();
        collect_all(&mut gc, &stack, &globals);
        for (_, header) in gc.tables.values() {
            assert_eq!(header.shade(gc.epoch), GcColor::White);
        }
    }

    /// Builds a tracker with: a rooted cycle, an unrooted garbage cycle,
    /// and a rooted weak table holding a dead value.
    fn build_mixed_heap() -> (GcTracker, Vec<Value>, Globals) {
        let mut gc = GcTracker::new();
        let mut stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        let root = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&root);
        let live_child = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&live_child);
        root.borrow_mut()
            .set_str("child", Value::table(live_child.clone()));
        drop(live_child);
        stack.push(Value::table(root.clone()));
        drop(root);

        let a = Rc::new(RefCell::new(VmTable::new()));
        let b = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&a);
        gc.register_table(&b);
        a.borrow_mut().set_str("other", Value::table(b.clone()));
        b.borrow_mut().set_str("other", Value::table(a.clone()));
        drop(a);
        drop(b);

        let weak = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&weak);
        let mt = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&mt);
        mt.borrow_mut().set_str("__mode", Value::str("v"));
        weak.borrow_mut().metatable = Some(mt.clone());
        drop(mt);
        let dead = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&dead);
        weak.borrow_mut()
            .fields
            .insert(StrRef::from("item"), Value::table(dead.clone()));
        drop(dead);
        stack.push(Value::table(weak.clone()));
        drop(weak);

        (gc, stack, globals)
    }

    #[test]
    fn test_gc_sweep_slices_match_drain() {
        // Drain path (existing behavior).
        let (mut g1, s1, gl1) = build_mixed_heap();
        let plan1 = g1.collect_plan(&s1, &gl1);
        assert!(plan1.queue.is_empty());
        let SweepPlan { plain, dropped, .. } = plan1;
        g1.sweep_finish(plain, dropped, Vec::new(), 0);
        // Weak entry pruned on both paths.
        let weak_entry_gone = |gc: &GcTracker| {
            gc.tables.values().all(|(weak_rc, _)| {
                let tbl = weak_rc.upgrade().expect("live table");
                let t = tbl.borrow();
                !(t.metatable.is_some() && t.fields.contains_key("item"))
            })
        };
        assert!(weak_entry_gone(&g1));

        // Sliced path, one unit at a time (hardest cursor workout).
        let (mut g2, s2, gl2) = build_mixed_heap();
        let plan2 = g2.collect_plan(&s2, &gl2);
        assert!(plan2.queue.is_empty());
        let SweepPlan { plain, dropped, .. } = plan2;
        g2.sweep_begin(plain, dropped, Vec::new(), 0);
        while !g2.sweep_slice(1) {}
        assert!(weak_entry_gone(&g2));

        assert_eq!(tracked(&g1), tracked(&g2));
        assert_eq!(g1.bytes_allocated, g2.bytes_allocated);
        assert_eq!(g1.last_freed, g2.last_freed);
        assert_eq!(g1.state, g2.state);
    }

    #[test]
    fn test_gc_sweep_staging_flags() {
        // Staged sweep state is observable: begin stages work, a zero
        // budget slice leaves it staged, draining finishes it.
        let (mut gc, stack, globals) = build_mixed_heap();
        assert!(!gc.sweeping);
        let plan = gc.collect_plan(&stack, &globals);
        let SweepPlan { plain, dropped, .. } = plan;
        gc.sweep_begin(plain, dropped, Vec::new(), 0);
        assert!(gc.sweeping);
        assert!(!gc.sweep_slice(0));
        assert!(gc.sweeping);
        assert!(gc.sweep_slice(usize::MAX));
        assert!(!gc.sweeping);
        assert_eq!(gc.state, GCState::Pause);
    }

    #[test]
    fn test_gc_reap_young_reclaims_acyclic_and_preserves_cycles() {
        let mut gc = GcTracker::new();
        let stack = Vec::new();
        let globals = crate::vm::hash::new_map();

        // 10 acyclic tables that immediately drop via Rc refcounting.
        for _ in 0..10 {
            let tmp = Rc::new(RefCell::new(VmTable::new()));
            gc.register_table(&tmp);
        }
        // 1 surviving live table + 1 unreachable 2-node cycle.
        let live = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&live);

        let cyc_a = Rc::new(RefCell::new(VmTable::new()));
        let cyc_b = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&cyc_a);
        gc.register_table(&cyc_b);
        cyc_a
            .borrow_mut()
            .set_str("peer", Value::table(cyc_b.clone()));
        cyc_b
            .borrow_mut()
            .set_str("peer", Value::table(cyc_a.clone()));
        drop(cyc_a);
        drop(cyc_b);

        assert_eq!(gc.young.len(), 13);
        let before = gc.bytes_allocated;

        // Reaping young frees the 10 dead acyclic entries and promotes the 3
        // surviving tables (live + 2-node cycle) into `tables`, emptying
        // `young` so survivors are never rescanned on later nursery reaps.
        let dropped = gc.reap_young();
        assert_eq!(dropped, 10 * 64);
        assert_eq!(gc.bytes_allocated, before - dropped);
        assert!(gc.young.is_empty());
        assert_eq!(gc.tables.len(), 3);

        // Subsequent full collection still collects the 2-node cycle and keeps `live`.
        let mut stack_with_live = stack;
        stack_with_live.push(Value::table(live.clone()));
        let freed = collect_all(&mut gc, &stack_with_live, &globals);
        assert_eq!(freed, 2 * 64);
        assert_eq!(tracked(&gc), 1);
    }

    #[test]
    fn test_gc_write_barrier_kv_grays_black_table_for_white_key() {
        let mut gc = GcTracker::new();

        let parent_rc = Rc::new(RefCell::new(VmTable::new()));
        let key_rc = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&parent_rc);
        gc.register_table(&key_rc);
        gc.begin_cycle();

        let p_ptr = Rc::as_ptr(&parent_rc);
        let epoch = gc.epoch;
        if let Some((_, h)) = gc.tables.get_mut(&p_ptr) {
            h.paint(epoch, GcColor::Black);
        }

        gc.write_barrier_kv(
            &Value::table(parent_rc.clone()),
            &Value::table(key_rc.clone()),
            &Value::int(1),
        );

        assert_eq!(color_of(&gc, &parent_rc), GcColor::Gray);
        assert_eq!(gc.gray_stack.len(), 1);
    }

    #[test]
    fn test_gc_ensure_table_registered_is_idempotent() {
        let mut gc = GcTracker::new();

        let tracked_tbl = Rc::new(RefCell::new(VmTable::new()));
        gc.register_table(&tracked_tbl);
        let bytes_after_first = gc.bytes_allocated;

        // Re-ensuring while still in `young` (within the recent window) must not double-register.
        gc.ensure_table_registered(&tracked_tbl);
        assert_eq!(gc.bytes_allocated, bytes_after_first);
        assert_eq!(tracked(&gc), 1);

        // Re-ensuring a nursery entry older than the 8-entry fast window must
        // promote and recognize it without double-registering or inflating bytes.
        let mut live_filler = Vec::new();
        for _ in 0..10 {
            let extra = Rc::new(RefCell::new(VmTable::new()));
            gc.register_table(&extra);
            live_filler.push(extra);
        }
        let bytes_with_filler = gc.bytes_allocated;
        gc.ensure_table_registered(&tracked_tbl);
        assert_eq!(gc.bytes_allocated, bytes_with_filler);
        assert_eq!(tracked(&gc), 11);

        // Paint black, mark finalized, and ensure again: header stays intact.
        let ptr = Rc::as_ptr(&tracked_tbl);
        let epoch = gc.epoch;
        if let Some((_, h)) = gc.tables.get_mut(&ptr) {
            h.paint(epoch, GcColor::Black);
            h.finalized = true;
        }
        gc.ensure_table_registered(&tracked_tbl);
        assert_eq!(gc.bytes_allocated, bytes_with_filler);
        assert_eq!(color_of(&gc, &tracked_tbl), GcColor::Black);
        assert!(gc.tables.get(&ptr).is_some_and(|(_, h)| h.finalized));

        // An untracked table gets registered once.
        let untracked = Rc::new(RefCell::new(VmTable::new()));
        gc.ensure_table_registered(&untracked);
        assert_eq!(tracked(&gc), 12);
        let bytes_after_second = gc.bytes_allocated;
        assert!(bytes_after_second > bytes_with_filler);
        gc.ensure_table_registered(&untracked);
        assert_eq!(gc.bytes_allocated, bytes_after_second);
        assert_eq!(tracked(&gc), 12);
        drop(live_filler);
    }
}
