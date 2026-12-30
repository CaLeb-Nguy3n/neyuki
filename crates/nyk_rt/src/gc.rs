//! The garbage collector of native builds: a stop-the-world mark and sweep
//! over a heap of its own, which holds every string, table, closure, cell,
//! buffer and big integer the program makes while it runs.
//!
//! # When it runs
//!
//! Only at a [`safepoint`]: when the generated code allocates (a table, a
//! closure, a cell, `..`) or calls a function of this runtime, once enough
//! has been allocated since the last collection, and in
//! `collectgarbage()`. Allocating never collects by itself, so a library
//! function may hold new values in Rust variables and collections for as
//! long as it does not call back into the program.
//!
//! # What it starts from
//!
//! - The machine stack and registers, conservatively: any word that is an
//!   address inside an object keeps the object, so the generated code needs
//!   no bookkeeping. The price is that a stale word can keep garbage a while
//!   longer. Objects never move.
//! - The stacks of coroutines that can still run: the running one, those
//!   waiting for a coroutine they resumed, and those whose handle is
//!   reachable. A suspended coroutine nobody can resume is closed.
//! - What a library function holds in a Rust collection while it calls back
//!   into the program, which it registers with [`with_roots`].
//! - The runtime's own state: globals, modules, library tables, extension
//!   handles and the task scheduler (`mark_roots`).
//!
//! The return area is not scanned: whoever calls a function takes its
//! results out before the next safepoint.
//!
//! # Weak tables and finalizers
//!
//! `__mode` and `__gc` work as on the VM: weak tables let go of tables and
//! buffers (strings and functions stay), and a finalizer runs once, newest
//! table first, and may bring its table back. An entry with a weak key is
//! kept only while something other than its own value refers to the key.
//!
//! # Pauses
//!
//! A collection is stop-the-world: the pause grows with the live heap. The VM
//! collects incrementally (`src/vm/gc.rs`: tri-color marking in slices with
//! write barriers). TODO(native incremental GC): do the same here. It needs a
//! barrier on every store into a table, cell or closure, both in the runtime's
//! Rust code and in the stores the LLVM backend emits inline, mark bits that
//! survive between slices (the per-cell kind byte already has room), and the
//! conservative stack scan redone in an atomic phase.
//!
//! # Layout
//!
//! Small objects live in 64 KiB blocks of equal cells, aligned to their size
//! so an address leads to its block; each block has a byte per cell with the
//! object's kind and mark. Bigger ones are allocated one by one.
//!
//! Setting `NEYUKI_GC_STRESS=1` collects at every safepoint and overwrites
//! what is freed, to turn a missing root into a failure that repeats.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error};
use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::ffi::c_void;
use std::hash::{BuildHasherDefault, Hasher};
use std::ptr::NonNull;

use num_bigint::BigInt;

use crate::fields::{Entry, Fields};
use crate::{
    NykVal, TAG_BIGINT, TAG_BUFFER, TAG_FN, TAG_ITER_PAIRS, TAG_ITER_SNAPSHOT, TAG_STRING,
    TAG_TABLE, Table, corolib, is_callable, metamethod,
};

/// The bytes of an object's kind; [`MARK`] is set on the live ones during a
/// collection.
const FREE: u8 = 0;
const STRING: u8 = 1;
const TABLE: u8 = 2;
const CLOSURE: u8 = 3;
const CELL: u8 = 4;
const BUFFER: u8 = 5;
const BIGINT: u8 = 6;
const MARK: u8 = 0x80;

/// The least that is allocated between two automatic collections.
const MIN_DEBT: usize = 4 * 1024 * 1024;

/// What a coroutine counts as besides its handle: about the stack it
/// touches. Its mapping also counts against the system's limit on those.
pub(crate) const COROUTINE_COST: usize = 64 * 1024;

// ---- the heap ------------------------------------------------------------------

const BLOCK: usize = 64 * 1024;
/// Blocks are allocated this many at a time.
const CHUNK_BLOCKS: usize = 16;
const CHUNK_LAYOUT: Layout = match Layout::from_size_align(BLOCK * CHUNK_BLOCKS, BLOCK) {
    Ok(layout) => layout,
    Err(_) => panic!("invalid chunk layout"),
};
const HEADER: usize = std::mem::size_of::<Block>();
/// The largest object that goes in a block.
const MAX_SMALL: usize = 8192;
/// The cell sizes, all multiples of 16.
const CLASSES: [usize; 30] = [
    16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224, 240, 256, 320, 384, 448, 512,
    640, 768, 1024, 1280, 1536, 2048, 2720, 4096, 5440, 8192,
];

/// The class of an object of `n` 16-byte units, for `n` up to
/// `MAX_SMALL / 16`.
const CLASS_OF: [u8; MAX_SMALL / 16 + 1] = {
    let mut table = [0; MAX_SMALL / 16 + 1];
    let (mut units, mut class) = (0, 0);
    while units < table.len() {
        if units * 16 > CLASSES[class] {
            class += 1;
        }
        table[units] = class as u8;
        units += 1;
    }
    table
};

/// The start of a block, followed by a kind byte per cell and the cells.
#[repr(C)]
struct Block {
    cell_size: usize,
    cells: usize,
    /// The offset of the first cell.
    first: usize,
    /// `2^32 / cell_size` rounded up, to divide by multiplying.
    inverse: u64,
}

/// An object as [`Heap::find`] sees it.
#[derive(Clone, Copy)]
struct Object {
    addr: usize,
    size: usize,
    kind: *mut u8,
}

/// Spreads block numbers over a hash table.
#[derive(Default)]
struct BlockHasher(u64);

impl Hasher for BlockHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.write_usize(usize::from(b));
        }
    }

    fn write_usize(&mut self, n: usize) {
        self.0 = (self.0 ^ n as u64)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(32);
    }
}

/// The blocks of one cell size and where to look for a free cell next.
#[derive(Default)]
struct Class {
    blocks: Vec<*mut Block>,
    block: usize,
    cell: usize,
}

struct Large {
    size: usize,
    kind: u8,
}

struct Heap {
    classes: [Class; CLASSES.len()],
    /// The numbers (`address / BLOCK`) of the blocks in `classes`.
    in_use: HashSet<usize, BuildHasherDefault<BlockHasher>>,
    /// Blocks of no class, ready to become part of one.
    spare: Vec<*mut Block>,
    chunks: Vec<*mut u8>,
    large: BTreeMap<usize, Large>,
    /// The range of addresses any object has ever had.
    low: usize,
    high: usize,
    /// Tables whose `__gc` has not run, in the order they got it.
    finalizable: Vec<*mut Table>,
}

const LARGE_ALIGN: usize = 16;

impl Heap {
    fn new() -> Self {
        Heap {
            classes: std::array::from_fn(|_| Class::default()),
            in_use: HashSet::default(),
            spare: Vec::new(),
            chunks: Vec::new(),
            large: BTreeMap::new(),
            low: usize::MAX,
            high: 0,
            finalizable: Vec::new(),
        }
    }

    /// Room for an object of `size` bytes, uninitialized, and the size it
    /// takes up.
    fn alloc(&mut self, size: usize, kind: u8) -> (*mut u8, usize) {
        if size > MAX_SMALL {
            return (self.alloc_large(size, kind), size);
        }
        let index = usize::from(CLASS_OF[size.div_ceil(16)]);
        loop {
            let class = &mut self.classes[index];
            while let Some(&block) = class.blocks.get(class.block) {
                // SAFETY: a block of this heap, whose header and kind bytes
                // `add_block` set up.
                unsafe {
                    let cells = (*block).cells;
                    let kinds = kinds(block);
                    while class.cell < cells {
                        let cell = class.cell;
                        class.cell += 1;
                        if *kinds.add(cell) == FREE {
                            *kinds.add(cell) = kind;
                            let at = (*block).first + cell * (*block).cell_size;
                            return (block.cast::<u8>().add(at), (*block).cell_size);
                        }
                    }
                }
                class.block += 1;
                class.cell = 0;
            }
            self.add_block(index);
        }
    }

    fn alloc_large(&mut self, size: usize, kind: u8) -> *mut u8 {
        let layout = large_layout(size);
        // SAFETY: the size is not zero.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        self.large.insert(ptr as usize, Large { size, kind });
        self.cover(ptr as usize, size);
        ptr
    }

    fn cover(&mut self, addr: usize, size: usize) {
        self.low = self.low.min(addr);
        self.high = self.high.max(addr + size);
    }

    /// Gives class `index` one more block, with every cell free.
    fn add_block(&mut self, index: usize) {
        let block = self.spare.pop().unwrap_or_else(|| {
            // SAFETY: the size is not zero.
            let chunk = unsafe { alloc(CHUNK_LAYOUT) };
            if chunk.is_null() {
                handle_alloc_error(CHUNK_LAYOUT);
            }
            self.chunks.push(chunk);
            self.cover(chunk as usize, CHUNK_LAYOUT.size());
            for i in (1..CHUNK_BLOCKS).rev() {
                // SAFETY: inside the chunk.
                self.spare.push(unsafe { chunk.add(i * BLOCK) }.cast());
            }
            chunk.cast()
        });
        let cell_size = CLASSES[index];
        let cells = (BLOCK - HEADER - 15) / (cell_size + 1);
        // SAFETY: the block is `BLOCK` bytes, unused, aligned to its size.
        unsafe {
            block.write(Block {
                cell_size,
                cells,
                first: (HEADER + cells).next_multiple_of(16),
                inverse: (1 << 32) / cell_size as u64 + 1,
            });
            kinds(block).write_bytes(FREE, cells);
        }
        self.in_use.insert(block as usize / BLOCK);
        self.classes[index].blocks.push(block);
    }

    /// The object that `addr` points to or into, if there is one.
    fn find(&self, addr: usize) -> Option<Object> {
        if addr < self.low || addr >= self.high {
            return None;
        }
        if self.in_use.contains(&(addr / BLOCK)) {
            let block = (addr & !(BLOCK - 1)) as *mut Block;
            // SAFETY: a block of this heap; the cell index is in range.
            unsafe {
                let offset = (addr % BLOCK).checked_sub((*block).first)?;
                let cell = ((offset as u64 * (*block).inverse) >> 32) as usize;
                if cell >= (*block).cells {
                    return None;
                }
                let kind = kinds(block).add(cell);
                return (*kind != FREE).then(|| Object {
                    addr: block as usize + (*block).first + cell * (*block).cell_size,
                    size: (*block).cell_size,
                    kind,
                });
            }
        }
        let (&start, large) = self.large.range(..=addr).next_back()?;
        (addr - start < large.size).then_some(Object {
            addr: start,
            size: large.size,
            kind: (&raw const large.kind).cast_mut(),
        })
    }

    /// Frees every object without a mark and clears the marks of the rest.
    fn sweep(&mut self, poison: bool) {
        for class in &mut self.classes {
            class.block = 0;
            class.cell = 0;
            class.blocks.retain(|&block| {
                let mut live = false;
                // SAFETY: a block of this heap; a cell that is not free
                // holds an object of its kind, which nothing refers to when
                // it has no mark.
                unsafe {
                    let kinds = kinds(block);
                    for cell in 0..(*block).cells {
                        let kind = *kinds.add(cell);
                        if kind & MARK != 0 {
                            *kinds.add(cell) = kind & !MARK;
                            live = true;
                        } else if kind != FREE {
                            let at = (*block).first + cell * (*block).cell_size;
                            let object = block.cast::<u8>().add(at);
                            drop_object(object, kind);
                            if poison {
                                object.write_bytes(0xdb, (*block).cell_size);
                            }
                            *kinds.add(cell) = FREE;
                        }
                    }
                }
                if !live {
                    self.in_use.remove(&(block as usize / BLOCK));
                    self.spare.push(block);
                }
                live
            });
        }
        self.large.retain(|&addr, large| {
            if large.kind & MARK != 0 {
                large.kind &= !MARK;
                return true;
            }
            // SAFETY: allocated by `alloc_large` with this layout; nothing
            // refers to it.
            unsafe {
                drop_object(addr as *mut u8, large.kind);
                if poison {
                    (addr as *mut u8).write_bytes(0xdb, large.size);
                }
                dealloc(addr as *mut u8, large_layout(large.size));
            }
            false
        });
        self.release_chunks();
    }

    /// Gives chunks with no block in use back to the system, but for what the
    /// program allocates until the next collection (see [`set_limit`]): it
    /// would have to ask for it again, page by page.
    fn release_chunks(&mut self) {
        let blocks = self.in_use.len().max(MIN_DEBT / BLOCK);
        if self.spare.len() < blocks + CHUNK_BLOCKS {
            return;
        }
        let mut keep = blocks.div_ceil(CHUNK_BLOCKS);
        let mut released = Vec::new();
        self.chunks.retain(|&chunk| {
            let first = chunk as usize / BLOCK;
            let used = (first..first + CHUNK_BLOCKS).any(|n| self.in_use.contains(&n));
            if used {
                return true;
            }
            if keep > 0 {
                keep -= 1;
                return true;
            }
            released.push(chunk as usize);
            false
        });
        released.sort_unstable();
        self.spare.retain(|&block| {
            let i = released.partition_point(|&chunk| chunk <= block as usize);
            i == 0 || block as usize - released[i - 1] >= CHUNK_LAYOUT.size()
        });
        for chunk in released {
            // SAFETY: allocated with this layout, and no block of it is in
            // use or spare any more.
            unsafe { dealloc(chunk as *mut u8, CHUNK_LAYOUT) };
        }
    }
}

fn large_layout(size: usize) -> Layout {
    Layout::from_size_align(size, LARGE_ALIGN)
        .unwrap_or_else(|_| crate::fail("memory allocation failed: object too large"))
}

/// The kind bytes of `block`.
///
/// # Safety
///
/// `block` must be a block of the heap.
unsafe fn kinds(block: *mut Block) -> *mut u8 {
    // SAFETY: they follow the header.
    unsafe { block.cast::<u8>().add(HEADER) }
}

/// Frees what an object owns outside the heap.
///
/// # Safety
///
/// `object` must be an object of kind `kind` that is not used again.
unsafe fn drop_object(object: *mut u8, kind: u8) {
    // SAFETY: guaranteed by the caller.
    unsafe {
        match kind {
            TABLE => object.cast::<Table>().drop_in_place(),
            BUFFER => object.cast::<Vec<u8>>().drop_in_place(),
            BIGINT => object.cast::<BigInt>().drop_in_place(),
            _ => {}
        }
    }
}

// ---- state -----------------------------------------------------------------------

/// Values a library function holds while it calls back into the program: a
/// list through the stack frames of [`with_roots`].
struct RootNode {
    vals: *const NykVal,
    len: usize,
    next: *const RootNode,
}

thread_local! {
    /// The thread's heap, made on first use and never dropped: the values
    /// that point into it may outlive this thread's destructors.
    static HEAP: Cell<*mut Heap> = const { Cell::new(std::ptr::null_mut()) };
    /// Bytes allocated since the last collection.
    static DEBT: Cell<usize> = const { Cell::new(0) };
    /// The debt at which a safepoint collects.
    static LIMIT: Cell<usize> = const { Cell::new(usize::MAX) };
    /// Bytes that survived the last collection.
    static LIVE: Cell<usize> = const { Cell::new(0) };
    static STOPPED: Cell<bool> = const { Cell::new(false) };
    static STRESS: Cell<bool> = const { Cell::new(false) };
    /// Whether a collection or its finalizers are running.
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
    /// The high end of the main program's stack; 0 until [`init`], and
    /// nothing is collected before.
    static MAIN_BASE: Cell<usize> = const { Cell::new(0) };
    /// How far down the main program's stack goes while a coroutine runs.
    static MAIN_LOW: Cell<usize> = const { Cell::new(0) };
    /// The innermost [`RootNode`] of the running stack.
    static ROOTS: Cell<*const RootNode> = const { Cell::new(std::ptr::null()) };
}

/// The thread's heap. The borrow must end before anything else here is
/// called.
fn heap<'a>() -> &'a mut Heap {
    let mut heap = HEAP.get();
    if heap.is_null() {
        heap = Box::into_raw(Box::new(Heap::new()));
        HEAP.set(heap);
    }
    // SAFETY: the heap is only touched by its thread, in the functions of
    // this module, none of which keep a borrow across a call to another.
    unsafe { &mut *heap }
}

/// Counts `bytes` allocated outside the heap for one of its objects.
pub(crate) fn grew(bytes: usize) {
    DEBT.set(DEBT.get().saturating_add(bytes));
}

fn set_limit() {
    LIMIT.set(if MAIN_BASE.get() == 0 || STOPPED.get() {
        usize::MAX
    } else if STRESS.get() {
        0
    } else {
        LIVE.get().max(MIN_DEBT)
    });
}

/// Turns the collector on for the program whose stack `base` is in. The
/// generated `main` calls it first, with the address of a variable of its
/// own; everything the program keeps on the stack is in the frames of the
/// functions `main` calls, below it.
#[unsafe(no_mangle)]
pub extern "C-unwind" fn __nyk_gc_init(base: *const c_void) {
    if cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        MAIN_BASE.set(base as usize);
    }
    STRESS.set(std::env::var_os("NEYUKI_GC_STRESS").is_some_and(|v| v == "1"));
    set_limit();
}

// ---- allocation --------------------------------------------------------------------

fn new_object(size: usize, kind: u8) -> (*mut u8, usize) {
    let (ptr, size) = heap().alloc(size, kind);
    grew(size);
    (ptr, size)
}

/// A new string holding `bytes`: their number, then the bytes, where the
/// value points, and a NUL.
pub(crate) fn new_string(bytes: &[u8]) -> NykVal {
    const LENGTH: usize = std::mem::size_of::<u64>();
    let (object, _) = new_object(LENGTH + bytes.len() + 1, STRING);
    // SAFETY: there is room for the length, the bytes and the NUL, and
    // objects are aligned to 16.
    let ptr = unsafe {
        object.cast::<u64>().write(bytes.len() as u64);
        object.add(LENGTH)
    };
    // SAFETY: as above.
    unsafe {
        ptr.copy_from_nonoverlapping(bytes.as_ptr(), bytes.len());
        ptr.add(bytes.len()).write(0);
    }
    NykVal::new(TAG_STRING, ptr as usize as i64)
}

pub(crate) fn new_table(table: Table) -> *mut Table {
    grew(table.outside_bytes());
    let (ptr, _) = new_object(std::mem::size_of::<Table>(), TABLE);
    let ptr = ptr.cast::<Table>();
    // SAFETY: there is room for a table, and cells are aligned to 16.
    unsafe { ptr.write(table) };
    ptr
}

/// The most entries of a new table that go in its own object.
const MAX_IN_PLACE: usize = 32;

/// A new, empty table with room for `array_cap` array elements and
/// `fields_cap` other entries, which follow the table in its object.
pub(crate) fn new_table_sized(array_cap: usize, fields_cap: usize) -> *mut Table {
    let array = Vec::with_capacity(array_cap);
    if fields_cap > MAX_IN_PLACE {
        return new_table(Table {
            array,
            hash: Fields::with_capacity(fields_cap),
            ..Table::default()
        });
    }
    grew(array_cap * size_of::<NykVal>());
    let size = size_of::<Table>() + fields_cap * size_of::<Entry>();
    let ptr = new_object(size, TABLE).0.cast::<Table>();
    // SAFETY: there is room for a table and the entries, which need no more
    // alignment than the table. Objects never move and the table goes with
    // its object, so the entries stay valid as long as it does.
    unsafe {
        let entries = NonNull::new_unchecked(ptr.add(1).cast::<Entry>());
        ptr.write(Table {
            array,
            hash: Fields::in_place(entries, fields_cap),
            ..Table::default()
        });
    }
    ptr
}

pub(crate) fn new_buffer(data: Vec<u8>) -> NykVal {
    grew(data.capacity());
    let (ptr, _) = new_object(std::mem::size_of::<Vec<u8>>(), BUFFER);
    // SAFETY: as for a table.
    unsafe { ptr.cast::<Vec<u8>>().write(data) };
    NykVal::new(TAG_BUFFER, ptr as usize as i64)
}

/// A new big integer; `bigint::value` is for one that may be small.
pub(crate) fn new_bigint(big: BigInt) -> NykVal {
    grew(bigint_bytes(&big));
    let (ptr, _) = new_object(std::mem::size_of::<BigInt>(), BIGINT);
    // SAFETY: as for a table.
    unsafe { ptr.cast::<BigInt>().write(big) };
    NykVal::new(TAG_BIGINT, ptr as usize as i64)
}

/// The memory of a big integer's digits, about.
fn bigint_bytes(big: &BigInt) -> usize {
    big.bits().div_ceil(64) as usize * 8
}

pub(crate) fn new_cell(val: NykVal) -> *mut NykVal {
    let (ptr, _) = new_object(std::mem::size_of::<NykVal>(), CELL);
    let ptr = ptr.cast::<NykVal>();
    // SAFETY: as for a table.
    unsafe { ptr.write(val) };
    ptr
}

/// A closure object: `code`, then the cells at `cells`.
pub(crate) fn new_closure(code: *mut c_void, cells: &[*mut c_void]) -> NykVal {
    let (ptr, size) = new_object(std::mem::size_of_val(cells) + size_of::<usize>(), CLOSURE);
    let words = ptr.cast::<*mut c_void>();
    // SAFETY: there is room for all the words. The rest is cleared because
    // every word after the first is taken for a cell.
    unsafe {
        words.write(code);
        words
            .add(1)
            .copy_from_nonoverlapping(cells.as_ptr(), cells.len());
        let used = (cells.len() + 1) * size_of::<usize>();
        ptr.add(used).write_bytes(0, size - used);
    }
    NykVal::new(TAG_FN, ptr as usize as i64)
}

/// Notes that `table` got a metatable (or a copy of one): if that has a
/// `__gc`, it runs once the table is garbage.
pub(crate) fn watch_finalizer(table: *mut Table) {
    let val = NykVal::new(TAG_TABLE, table as usize as i64);
    // SAFETY: a table of this runtime.
    let known = unsafe { &mut (*table).finalizer_known };
    if !*known && metamethod(val, c"__gc").is_some_and(is_callable) {
        *known = true;
        heap().finalizable.push(table);
    }
}

// ---- roots on the stack --------------------------------------------------------------

/// Runs `f`, which calls back into the program, keeping `vals` alive: for
/// values a library function holds in a `Vec` rather than on its stack.
pub(crate) fn with_roots<T>(vals: &[NykVal], f: impl FnOnce() -> T) -> T {
    /// Takes the node off the list, however `f` ends.
    struct Pop(*const RootNode);
    impl Drop for Pop {
        fn drop(&mut self) {
            ROOTS.set(self.0);
        }
    }
    let node = RootNode {
        vals: vals.as_ptr(),
        len: vals.len(),
        next: ROOTS.get(),
    };
    let _pop = Pop(node.next);
    ROOTS.set(&node);
    f()
}

/// The running stack's list of roots, as a number to put away while another
/// stack runs.
pub(crate) fn roots_head() -> usize {
    ROOTS.get() as usize
}

pub(crate) fn set_roots_head(head: usize) {
    ROOTS.set(head as *const RootNode);
}

pub(crate) fn set_main_low(low: usize) {
    MAIN_LOW.set(low);
}

/// Stores the registers a function must preserve, which may hold values of
/// its callers, in this function's frame and passes `f` the frame's low end:
/// from there up, the stack holds every value of the callers.
#[inline(never)]
pub(crate) fn with_stack_low<T>(f: impl FnOnce(usize) -> T) -> T {
    let mut saved = [0usize; 32];
    let low: usize;
    // SAFETY: stores registers in `saved`, which has room for them.
    #[cfg(target_arch = "x86_64")]
    unsafe {
        std::arch::asm!(
            "mov [{s}], rbx",
            "mov [{s} + 8], rbp",
            "mov [{s} + 16], r12",
            "mov [{s} + 24], r13",
            "mov [{s} + 32], r14",
            "mov [{s} + 40], r15",
            "mov {low}, rsp",
            s = in(reg) saved.as_mut_ptr(),
            low = out(reg) low,
            options(nostack, preserves_flags),
        );
    }
    // Windows has more of them, vector registers included.
    // SAFETY: as above.
    #[cfg(all(target_arch = "x86_64", windows))]
    unsafe {
        std::arch::asm!(
            "mov [{s} + 48], rdi",
            "mov [{s} + 56], rsi",
            "movups [{s} + 64], xmm6",
            "movups [{s} + 80], xmm7",
            "movups [{s} + 96], xmm8",
            "movups [{s} + 112], xmm9",
            "movups [{s} + 128], xmm10",
            "movups [{s} + 144], xmm11",
            "movups [{s} + 160], xmm12",
            "movups [{s} + 176], xmm13",
            "movups [{s} + 192], xmm14",
            "movups [{s} + 208], xmm15",
            s = in(reg) saved.as_mut_ptr(),
            options(nostack, preserves_flags),
        );
    }
    // SAFETY: as above.
    #[cfg(target_arch = "aarch64")]
    unsafe {
        std::arch::asm!(
            "stp x19, x20, [{s}]",
            "stp x21, x22, [{s}, #16]",
            "stp x23, x24, [{s}, #32]",
            "stp x25, x26, [{s}, #48]",
            "stp x27, x28, [{s}, #64]",
            "str x29, [{s}, #80]",
            "stp d8, d9, [{s}, #96]",
            "stp d10, d11, [{s}, #112]",
            "stp d12, d13, [{s}, #128]",
            "stp d14, d15, [{s}, #144]",
            "mov {low}, sp",
            s = in(reg) saved.as_mut_ptr(),
            low = out(reg) low,
            options(nostack, preserves_flags),
        );
    }
    // `init` leaves the collector off here.
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        low = saved.as_mut_ptr() as usize;
    }
    let result = f(low);
    // Still in use, so it is not optimized out before `f` ran.
    std::hint::black_box(&saved);
    result
}

// ---- marking ----------------------------------------------------------------------------

/// A stack that is not running: the values in its frames.
pub(crate) struct ParkedStack {
    pub(crate) low: usize,
    pub(crate) base: usize,
    pub(crate) roots: usize,
}

/// A collection in progress.
pub(crate) struct Marker {
    heap: *mut Heap,
    /// Marked objects whose contents are not marked yet.
    pending: Vec<Object>,
    /// Marked tables with weak values, whose dead entries go at the end.
    weak_values: Vec<*mut Table>,
    /// Marked tables with weak keys, likewise.
    weak_keys: Vec<*mut Table>,
    live: usize,
    /// The last metatable asked for its `__mode`, and the answer.
    last_mode: (*mut Table, bool, bool),
}

impl Marker {
    /// Marks the object `addr` is in, if there is one.
    fn mark_addr(&mut self, addr: usize) {
        // SAFETY: the heap lives as long as its thread, and nothing else
        // touches it during a collection.
        let Some(object) = (unsafe { &*self.heap }).find(addr) else {
            return;
        };
        // SAFETY: the kind byte of an object.
        unsafe {
            if *object.kind & MARK != 0 {
                return;
            }
            *object.kind |= MARK;
            self.live += object.size;
            if *object.kind != STRING | MARK {
                self.pending.push(object);
            }
        }
    }

    pub(crate) fn mark(&mut self, val: NykVal) {
        if matches!(
            val.tag,
            TAG_STRING
                | TAG_TABLE
                | TAG_FN
                | TAG_BUFFER
                | TAG_ITER_SNAPSHOT
                | TAG_ITER_PAIRS
                | TAG_BIGINT
        ) {
            self.mark_addr(val.raw as usize);
        }
    }

    pub(crate) fn mark_all<'a>(&mut self, vals: impl IntoIterator<Item = &'a NykVal>) {
        for &val in vals {
            self.mark(val);
        }
    }

    /// Marks what the words from `low` to `base` point to.
    fn mark_stack(&mut self, low: usize, base: usize) {
        let mut at = low.next_multiple_of(size_of::<usize>());
        while at + size_of::<usize>() <= base {
            // SAFETY: part of a stack that is in use, all of which is
            // mapped. The words need not be initialized or mean anything,
            // hence the volatile read.
            self.mark_addr(unsafe { (at as *const usize).read_volatile() });
            at += size_of::<usize>();
        }
    }

    fn mark_root_nodes(&mut self, head: usize) {
        let mut node = head as *const RootNode;
        // SAFETY: the nodes are in frames of `with_roots` that have not
        // returned, and so are the values they borrow.
        while let Some(roots) = unsafe { node.as_ref() } {
            self.mark_all(unsafe { std::slice::from_raw_parts(roots.vals, roots.len) });
            node = roots.next;
        }
    }

    pub(crate) fn mark_parked(&mut self, stack: &ParkedStack) {
        self.mark_stack(stack.low, stack.base);
        self.mark_root_nodes(stack.roots);
    }

    /// Whether a weak table still holds `val`: a table or buffer that is
    /// marked, or anything else.
    pub(crate) fn is_live(&self, val: NykVal) -> bool {
        if !matches!(val.tag, TAG_TABLE | TAG_BUFFER) {
            return true;
        }
        // SAFETY: as in `mark_addr`.
        unsafe { (*self.heap).find(val.raw as usize) }
            // SAFETY: the kind byte of an object.
            .is_none_or(|object| unsafe { *object.kind & MARK != 0 })
    }

    /// Whether `table` has weak keys and weak values.
    fn mode(&mut self, table: &Table) -> (bool, bool) {
        let Some(meta) = table.meta else {
            return (false, false);
        };
        if self.last_mode.0 != meta {
            // SAFETY: a metatable is a table of this runtime.
            let mode = unsafe { &*meta }.get(NykVal::static_str(c"__mode"));
            let mode = crate::args::bytes_of(mode).unwrap_or_default();
            self.last_mode = (meta, mode.contains(&b'k'), mode.contains(&b'v'));
        }
        (self.last_mode.1, self.last_mode.2)
    }

    fn trace_table(&mut self, ptr: *mut Table) {
        // SAFETY: a marked table; the program is stopped.
        let table = unsafe { &*ptr };
        self.live += table.outside_bytes();
        if let Some(meta) = table.meta {
            self.mark_addr(meta as usize);
        }
        if let Some(id) = table.thread {
            corolib::mark_coroutine(self, id);
        }
        let (weak_keys, weak_values) = self.mode(table);
        if !weak_keys && !weak_values {
            self.mark_all(&table.array);
            for (key, val) in table.hash.iter() {
                self.mark(key);
                self.mark(val);
            }
            return;
        }
        // Strings and functions are not weak.
        let strong = |val: NykVal| !matches!(val.tag, TAG_TABLE | TAG_BUFFER);
        if weak_values {
            self.weak_values.push(ptr);
        }
        if weak_keys {
            self.weak_keys.push(ptr);
        }
        for &val in &table.array {
            if !weak_values || strong(val) {
                self.mark(val);
            }
        }
        for (key, val) in table.hash.iter() {
            if !weak_keys || strong(key) {
                self.mark(key);
                if !weak_values || strong(val) {
                    self.mark(val);
                }
            }
        }
    }

    /// Marks everything the marked objects lead to.
    fn propagate(&mut self) {
        loop {
            while let Some(object) = self.pending.pop() {
                // SAFETY: an object of its kind; the program is stopped.
                unsafe {
                    match *object.kind & !MARK {
                        TABLE => self.trace_table(object.addr as *mut Table),
                        CELL => self.mark(*(object.addr as *const NykVal)),
                        BUFFER => self.live += (*(object.addr as *const Vec<u8>)).capacity(),
                        BIGINT => self.live += bigint_bytes(&*(object.addr as *const BigInt)),
                        CLOSURE => {
                            let words = object.addr as *const usize;
                            for i in 1..object.size / size_of::<usize>() {
                                self.mark_addr(*words.add(i));
                            }
                        }
                        _ => {}
                    }
                }
            }
            // The value of a weak key counts once the key is known to live.
            for i in 0..self.weak_keys.len() {
                // SAFETY: a marked table.
                let table = unsafe { &*self.weak_keys[i] };
                let (_, weak_values) = self.mode(table);
                for (key, val) in table.hash.iter() {
                    if self.is_live(key)
                        && (!weak_values || !matches!(val.tag, TAG_TABLE | TAG_BUFFER))
                    {
                        self.mark(val);
                    }
                }
            }
            if self.pending.is_empty() {
                return;
            }
        }
    }

    /// Removes the entries of weak tables whose value is dead.
    fn clear_weak_values(&mut self) {
        for &ptr in &self.weak_values {
            // SAFETY: a marked table; the program is stopped.
            let table = unsafe { &mut *ptr };
            let mut cleared = false;
            for val in &mut table.array {
                if !self.is_live(*val) {
                    *val = NykVal::NIL;
                    cleared = true;
                }
            }
            if cleared {
                table.trim();
            }
            table.hash.retain(|_, val| self.is_live(val));
        }
    }

    /// Removes the entries of weak tables whose key is dead.
    fn clear_weak_keys(&mut self) {
        for &ptr in &self.weak_keys {
            // SAFETY: as above.
            let table = unsafe { &mut *ptr };
            table.hash.retain(|key, _| self.is_live(key));
        }
    }
}

// ---- collecting ---------------------------------------------------------------------------

/// Where the program can stop for a collection: collects if enough has been
/// allocated. Every value the caller still needs must be on its stack or a
/// root.
#[inline]
pub(crate) fn safepoint() {
    if DEBT.get() >= LIMIT.get()
        && let Err(msg) = collect()
    {
        crate::raise(msg);
    }
}

/// Collects garbage and runs finalizers, returning the first error one of
/// them raised. Does nothing while a collection is running, finalizers
/// included.
pub(crate) fn collect() -> Result<(), Vec<u8>> {
    if MAIN_BASE.get() == 0 || ACTIVE.get() {
        return Ok(());
    }
    clear_dead_stack();
    collect_now()
}

/// Overwrites the part of the stack that the functions below are about to
/// use. What calls that have returned left there would otherwise show
/// through the gaps in their frames, and keep garbage alive.
#[inline(never)]
fn clear_dead_stack() {
    std::hint::black_box(&mut [0usize; 512]);
}

#[inline(never)]
fn collect_now() -> Result<(), Vec<u8>> {
    /// Ends the collection, however the finalizers end.
    struct Active;
    impl Drop for Active {
        fn drop(&mut self) {
            ACTIVE.set(false);
        }
    }
    ACTIVE.set(true);
    let _active = Active;
    let garbage = with_stack_low(mark_and_sweep);
    if garbage.is_empty() {
        return Ok(());
    }
    finalize(&garbage)
}

/// Runs the finalizers of `garbage` in order and returns the first error.
#[inline(never)]
fn finalize(garbage: &[NykVal]) -> Result<(), Vec<u8>> {
    // The results of a call may be in the return area on their way to the
    // caller, and a finalizer's own must not replace them.
    let area = crate::RETURN_AREA.take();
    let mut first_error = Ok(());
    with_roots(garbage, || {
        for &table in garbage {
            if let Some(handler) = metamethod(table, c"__gc").filter(|&h| is_callable(h)) {
                let ran =
                    crate::as_callback(|| crate::protect(|| crate::call_direct(handler, &[table])));
                if first_error.is_ok() {
                    first_error = ran.map(|_| ());
                }
            }
        }
    });
    crate::RETURN_AREA.set(area);
    first_error
}

/// Marks from the roots, with the running stack from `low` up, and frees
/// the rest. Returns the tables to finalize, in that order, which are kept.
/// Not inlined, as its frame would be scanned.
#[inline(never)]
fn mark_and_sweep(low: usize) -> Vec<NykVal> {
    let heap: *mut Heap = heap();
    let mut marker = Marker {
        heap,
        pending: Vec::new(),
        weak_values: Vec::new(),
        weak_keys: Vec::new(),
        live: 0,
        last_mode: (std::ptr::null_mut(), false, false),
    };
    let running = corolib::mark_resumed(&mut marker);
    let main = ParkedStack {
        low: if running.is_some() {
            MAIN_LOW.get()
        } else {
            low
        },
        base: MAIN_BASE.get(),
        roots: running.as_ref().map_or_else(roots_head, |r| r.main_roots),
    };
    marker.mark_parked(&main);
    if let Some(running) = running {
        marker.mark_parked(&ParkedStack {
            low,
            base: running.base,
            roots: roots_head(),
        });
    }
    crate::mark_roots(&mut marker);
    marker.propagate();

    // Garbage with a finalizer gets it first. Weak values go before, so
    // that the finalizer does not find its table in one.
    marker.clear_weak_values();
    // SAFETY: as in `Marker::mark_addr`.
    let finalizable = std::mem::take(unsafe { &mut (*heap).finalizable });
    let mut garbage = Vec::new();
    let mut waiting = Vec::with_capacity(finalizable.len());
    for table in finalizable {
        let val = NykVal::new(TAG_TABLE, table as usize as i64);
        if marker.is_live(val) {
            waiting.push(table);
        } else {
            garbage.push(val);
        }
    }
    garbage.reverse();
    // SAFETY: as above.
    unsafe { (*heap).finalizable = waiting };
    marker.mark_all(&garbage);
    marker.propagate();
    marker.clear_weak_values();
    marker.clear_weak_keys();

    // Unwinds their stacks, so before what those refer to is freed.
    corolib::close_unreachable(&marker);
    // SAFETY: as above.
    unsafe { (*heap).sweep(STRESS.get()) };
    LIVE.set(marker.live);
    DEBT.set(0);
    set_limit();
    garbage
}

// ---- collectgarbage --------------------------------------------------------------------------

/// `collectgarbage(option?, arg?)`, as on the VM. A `"step"` is a whole
/// collection here, so no work ever remains after one.
pub(crate) fn collectgarbage(args: &[NykVal]) -> Result<Vec<NykVal>, String> {
    let option = args
        .first()
        .map_or_else(|| b"collect".to_vec(), |&v| crate::to_text(v));
    let result = match option.as_slice() {
        b"collect" => {
            collect().unwrap_or_else(|msg| crate::raise(msg));
            NykVal::int(0)
        }
        b"step" => {
            collect().unwrap_or_else(|msg| crate::raise(msg));
            NykVal::bool(false)
        }
        b"count" => NykVal::float((LIVE.get() + DEBT.get()) as f64 / 1024.0),
        b"isrunning" => NykVal::bool(!STOPPED.get()),
        b"stop" | b"restart" => {
            STOPPED.set(option == b"stop");
            set_limit();
            NykVal::NIL
        }
        _ => {
            return Err(format!(
                "unknown collectgarbage option '{}'",
                String::from_utf8_lossy(&option)
            ));
        }
    };
    Ok(vec![result])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::args::{array, set_field, table_of};

    /// Runs `f` as the program, with the collector on. Each test has a
    /// thread, and so a heap, of its own.
    fn program(f: fn()) {
        let base = 0usize;
        __nyk_gc_init((&raw const base).cast());
        assert_ne!(MAIN_BASE.get(), 0);
        call(f);
    }

    /// Calls `f` so that its frame is gone afterwards.
    #[inline(never)]
    fn call<T>(f: impl FnOnce() -> T) -> T {
        std::hint::black_box(f)()
    }

    fn objects() -> usize {
        let heap = heap();
        let small: usize = heap
            .classes
            .iter()
            .flat_map(|class| &class.blocks)
            // SAFETY: blocks of this heap.
            .map(|&block| unsafe {
                (0..(*block).cells)
                    .filter(|&cell| *kinds(block).add(cell) != FREE)
                    .count()
            })
            .sum();
        small + heap.large.len()
    }

    #[test]
    fn every_size_is_found_from_any_address_inside_it() {
        for size in (1..=300).chain([1000, 4097, 8191, 8192, 8193, 100_000]) {
            let (ptr, room) = heap().alloc(size, STRING);
            let addr = ptr as usize;
            assert!(room >= size && addr.is_multiple_of(16), "{}", size);
            for inside in [addr, addr + size / 2, addr + room - 1] {
                let object = heap().find(inside).expect("inside the object");
                assert_eq!((object.addr, object.size), (addr, room));
            }
            // The next cell, if any, is free.
            assert!(heap().find(addr + room).is_none(), "{}", size);
        }
        assert!(heap().find(0).is_none());
        assert!(heap().find(c"static".as_ptr() as usize).is_none());
        assert!(heap().find(usize::MAX).is_none());
    }

    #[test]
    fn garbage_goes_and_what_roots_reach_stays() {
        program(|| {
            let kept = array(Vec::new());
            let table = kept.raw as usize as *mut Table;
            call(|| {
                for i in 0..5000 {
                    let cell = new_cell(new_string(format!("value {}", i).as_bytes()));
                    let f = new_closure(std::ptr::null_mut(), &[cell.cast()]);
                    let garbage = array(vec![f, new_string(&[b'x'; 20_000][..i * 4])]);
                    if i % 100 == 0 {
                        // SAFETY: a table of this runtime.
                        unsafe { &mut *table }.push(f);
                    } else {
                        // A cycle, which must not keep itself.
                        // SAFETY: as above.
                        unsafe { &mut *(garbage.raw as usize as *mut Table) }.push(garbage);
                    }
                }
            });
            assert!(objects() > 20_000);
            with_roots(&[kept], || collect().unwrap());
            // 50 closures, cells and strings, the table, and at most a few
            // that a stale word keeps.
            assert!((151..200).contains(&objects()), "{}", objects());
            for (i, f) in unsafe { &*table }.array.iter().enumerate() {
                // SAFETY: a closure of one cell, which holds a string.
                let text = unsafe {
                    let cell = *(f.raw as usize as *const *const NykVal).add(1);
                    (*cell).str_bytes()
                };
                assert_eq!(text, format!("value {}", i * 100).as_bytes());
            }
            assert_eq!(DEBT.get(), 0);
        });
    }

    #[test]
    fn memory_a_table_grows_by_counts() {
        program(|| {
            let table = array(Vec::new());
            // SAFETY: a table of this runtime.
            let t = unsafe { &mut *(table.raw as usize as *mut Table) };
            let before = DEBT.get();
            for i in 0..1000 {
                t.set(NykVal::int(i + 1), NykVal::int(i)).unwrap();
                t.set(NykVal::int(-i - 1), NykVal::int(i)).unwrap();
            }
            assert_eq!(DEBT.get() - before, t.outside_bytes());
            assert!(t.outside_bytes() >= 1000 * 16 + 1000 * 48);
        });
    }

    #[test]
    fn a_table_keeps_the_string_it_finds_an_entry_by() {
        program(|| {
            STRESS.set(true);
            let table = table_of(Table::default());
            // SAFETY: a table of this runtime.
            let t = || unsafe { &mut *(table.raw as usize as *mut Table) };
            call(|| t().set(new_string(b"key"), NykVal::int(1)).unwrap());
            call(|| t().set(new_string(b"key"), NykVal::int(2)).unwrap());
            with_roots(&[table], || collect().unwrap());
            assert_eq!(t().get(NykVal::static_str(c"key")), NykVal::int(2));
        });
    }

    #[test]
    fn a_weak_key_is_not_kept_by_its_own_value() {
        program(|| {
            let meta = {
                let mut meta = Table::default();
                set_field(&mut meta, c"__mode", NykVal::static_str(c"k"));
                new_table(meta)
            };
            let weak = table_of(Table {
                meta: Some(meta),
                ..Table::default()
            });
            // SAFETY: a table of this runtime.
            let t = || unsafe { &mut *(weak.raw as usize as *mut Table) };
            let key = array(Vec::new());
            t().set(key, array(vec![NykVal::int(7)])).unwrap();
            call(|| {
                for _ in 0..100 {
                    let dead = array(Vec::new());
                    t().set(dead, array(vec![dead])).unwrap();
                }
            });
            with_roots(&[weak, key], || collect().unwrap());
            assert!(t().hash.len() < 5, "{}", t().hash.len());
            // SAFETY: as above.
            let val = unsafe { &*(t().get(key).raw as usize as *const Table) };
            assert_eq!(val.get(NykVal::int(1)), NykVal::int(7));
        });
    }

    #[test]
    fn empty_chunks_go_back_to_the_system() {
        program(|| {
            call(|| {
                for _ in 0..5000 {
                    new_string(&[b'x'; 4000]);
                }
            });
            assert!(heap().chunks.len() > 15);
            collect().unwrap();
            // Enough for the next `MIN_DEBT` bytes stays.
            assert!(heap().chunks.len() <= 6, "{}", heap().chunks.len());
            // What is left is still in order.
            for _ in 0..1000 {
                new_string(&[b'y'; 4000]);
            }
            assert!(objects() >= 1000);
        });
    }
}
