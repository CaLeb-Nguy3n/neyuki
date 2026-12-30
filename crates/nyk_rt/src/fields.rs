//! The part of a table for keys outside its array part: a list of entries in
//! the order they were added, which generated code reads directly, and once
//! there are more than a few, an index to find them by hash.
//!
//! Most tables are records with a handful of fields, so what matters is that
//! making one is cheap and that a field is found without hashing its name:
//!
//! - the entries of a table constructor live in the table's own cell of the
//!   collected heap (see `gc::new_table_sized`), so it needs no allocation
//!   besides that one;
//! - a place in the program that reads or writes `t.name` remembers the
//!   position it last found that name at. Tables made by the same code have
//!   the same fields at the same positions, so the name is nearly always there
//!   again, which comparing two pointers shows. The generated code does that
//!   itself (`__nyk_get_field` in `src/compiler/llvm/runtime.rs`) and calls
//!   [`Fields::find_name`] otherwise.

use std::alloc::{Layout, alloc, dealloc, handle_alloc_error, realloc};

use std::hash::Hasher;
use std::ptr::NonNull;

use crate::{NykVal, TAG_STRING, hash::FxHasher};

/// A key as the script gave it, after `normalize_key`, and its value, which
/// is never nil. The generated code relies on this layout.
#[repr(C)]
#[derive(Clone, Copy)]
pub(crate) struct Entry {
    pub key: NykVal,
    pub val: NykVal,
}

/// Up to this many entries are searched one by one.
const SMALL: usize = 8;

/// The entries by hash, with open addressing: 0 for a free slot, else the
/// hash in the upper half and the position plus one in the lower one.
struct Index {
    slots: Vec<u64>,
}

impl Index {
    fn mask(&self) -> usize {
        self.slots.len() - 1
    }

    fn add(&mut self, hash: u32, pos: usize) {
        let mask = self.mask();
        let mut at = hash as usize & mask;
        while self.slots[at] != 0 {
            at = (at + 1) & mask;
        }
        self.slots[at] = u64::from(hash) << 32 | (pos as u64 + 1);
    }

    /// The slot of the entry at `pos`, whose key has the hash `hash`.
    fn slot_of(&self, hash: u32, pos: usize) -> usize {
        let mask = self.mask();
        let mut at = hash as usize & mask;
        while self.slots[at] as u32 as usize != pos + 1 {
            at = (at + 1) & mask;
        }
        at
    }

    /// Frees slot `hole`, moving later ones up so that no search stops early.
    fn free(&mut self, mut hole: usize) {
        let mask = self.mask();
        let mut at = hole;
        loop {
            at = (at + 1) & mask;
            let slot = self.slots[at];
            if slot == 0 {
                break;
            }
            let home = (slot >> 32) as usize & mask;
            if at.wrapping_sub(home) & mask >= at.wrapping_sub(hole) & mask {
                self.slots[hole] = slot;
                hole = at;
            }
        }
        self.slots[hole] = 0;
    }
}

/// See the module's documentation. The generated code reads `entries` and
/// `len`, so they stay first.
#[repr(C)]
pub(crate) struct Fields {
    entries: NonNull<Entry>,
    len: u32,
    cap: u32,
    index: Option<Box<Index>>,
    /// Whether `entries` is an allocation of its own.
    owned: bool,
}

impl Default for Fields {
    fn default() -> Self {
        Fields {
            entries: NonNull::dangling(),
            len: 0,
            cap: 0,
            index: None,
            owned: false,
        }
    }
}

impl Drop for Fields {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: allocated by `reserve` with this layout.
            unsafe { dealloc(self.entries.as_ptr().cast(), layout(self.cap)) };
        }
    }
}

impl Clone for Fields {
    fn clone(&self) -> Self {
        let mut copy = Fields::with_capacity(self.len());
        copy.extend_from(self);
        copy
    }
}

fn layout(cap: u32) -> Layout {
    Layout::array::<Entry>(cap as usize)
        .unwrap_or_else(|_| crate::fail("memory allocation failed: object too large"))
}

/// Whether two keys are the same one: strings by content, the rest by value
/// or identity.
#[inline]
fn is_same(a: NykVal, b: NykVal) -> bool {
    a.tag == b.tag && (a.raw == b.raw || (a.tag == TAG_STRING && is_same_text(a, b)))
}

#[inline]
fn is_same_text(a: NykVal, b: NykVal) -> bool {
    // SAFETY: string values come from the program or this runtime.
    unsafe { a.str_bytes() == b.str_bytes() }
}

fn hash_of(key: NykVal) -> u32 {
    let mut hasher = FxHasher::default();
    if key.tag == TAG_STRING {
        // SAFETY: string values come from the program.
        hasher.write(unsafe { key.str_bytes() });
    } else {
        hasher.write_u8(key.tag);
        hasher.write_u64(key.raw as u64);
    }
    let hash = hasher.finish();
    (hash ^ (hash >> 32)) as u32
}

impl Fields {
    /// Where `entries` and `len` are.
    #[cfg(test)]
    pub fn layout_offsets() -> (usize, usize) {
        (
            std::mem::offset_of!(Fields, entries),
            std::mem::offset_of!(Fields, len),
        )
    }

    pub fn with_capacity(cap: usize) -> Self {
        let mut fields = Fields::default();
        if cap > 0 {
            fields.reserve(cap);
        }
        fields
    }

    /// No entries yet, with room for `cap` at `entries`.
    ///
    /// # Safety
    ///
    /// That memory must stay valid for as long as the result is in use.
    pub unsafe fn in_place(entries: NonNull<Entry>, cap: usize) -> Self {
        Fields {
            entries,
            len: 0,
            cap: cap as u32,
            index: None,
            owned: false,
        }
    }

    pub fn len(&self) -> usize {
        self.len as usize
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The memory it has allocated.
    pub fn outside_bytes(&self) -> usize {
        let entries = if self.owned { self.cap as usize } else { 0 };
        entries * size_of::<Entry>() + self.index.as_ref().map_or(0, |i| i.slots.capacity() * 8)
    }

    fn entries(&self) -> &[Entry] {
        // SAFETY: the first `len` entries are initialized.
        unsafe { std::slice::from_raw_parts(self.entries.as_ptr(), self.len()) }
    }

    fn entries_mut(&mut self) -> &mut [Entry] {
        // SAFETY: as above.
        unsafe { std::slice::from_raw_parts_mut(self.entries.as_ptr(), self.len()) }
    }

    /// The keys and values, in no particular order.
    pub fn iter(&self) -> impl Iterator<Item = (NykVal, NykVal)> + '_ {
        self.entries().iter().map(|e| (e.key, e.val))
    }

    /// Makes room for `cap` entries in all.
    fn reserve(&mut self, cap: usize) {
        let Ok(cap) = u32::try_from(cap) else {
            crate::fail("memory allocation failed: object too large");
        };
        let new = layout(cap);
        // SAFETY: the size is not zero; an owned allocation has the old
        // layout, and the entries of any other are copied.
        let ptr = unsafe {
            if self.owned {
                realloc(self.entries.as_ptr().cast(), layout(self.cap), new.size())
            } else {
                alloc(new)
            }
        };
        let Some(ptr) = NonNull::new(ptr.cast::<Entry>()) else {
            handle_alloc_error(new);
        };
        if !self.owned {
            // SAFETY: both have room for `len` entries.
            unsafe { ptr.copy_from_nonoverlapping(self.entries, self.len()) };
        }
        self.entries = ptr;
        self.cap = cap;
        self.owned = true;
    }

    /// The position of `key`, which `normalize_key` has accepted.
    #[inline]
    fn find(&self, key: NykVal) -> Option<usize> {
        let Some(index) = &self.index else {
            return self.entries().iter().position(|e| is_same(e.key, key));
        };
        let hash = hash_of(key);
        let mask = index.mask();
        let mut at = hash as usize & mask;
        loop {
            let slot = index.slots[at];
            if slot == 0 {
                return None;
            }
            let pos = slot as u32 as usize - 1;
            if (slot >> 32) as u32 == hash && is_same(self.entries()[pos].key, key) {
                return Some(pos);
            }
            at = (at + 1) & mask;
        }
    }

    #[inline]
    pub fn get(&self, key: NykVal) -> Option<NykVal> {
        self.find(key).map(|pos| self.entries()[pos].val)
    }

    pub fn contains(&self, key: NykVal) -> bool {
        self.find(key).is_some()
    }

    /// The value of the string constant `name`, tried first at the position
    /// `site` and looked for otherwise. `site` is then set to where it was
    /// found, and the key there to `name` itself, so that comparing pointers is
    /// enough the next time.
    #[inline]
    pub fn find_name(&mut self, name: NykVal, site: &mut u32) -> Option<&mut NykVal> {
        let mut pos = *site as usize;
        if self.entries().get(pos).is_none_or(|e| e.key != name) {
            pos = self.find(name)?;
            *site = pos as u32;
            // The same text, in memory that is never freed.
            self.entries_mut()[pos].key = name;
        }
        Some(&mut self.entries_mut()[pos].val)
    }

    /// Moves the entries of `keys`, which are distinct, to the front in that
    /// order, skipping those that are not there, and gives each the key from
    /// `keys` (the same text). The other entries follow in no particular
    /// order. Returns how many were found.
    ///
    /// A struct instance has its fields in the order of the declaration this
    /// way, however it was made, so that every place that reads one finds it
    /// at the same position (see `structs.rs`).
    pub fn arrange(&mut self, keys: impl IntoIterator<Item = NykVal>) -> usize {
        let (mut next, mut moved) = (0, false);
        for key in keys {
            let entries = self.entries_mut();
            let Some(at) = entries[next..]
                .iter()
                .position(|e| is_same(e.key, key))
                .map(|at| at + next)
            else {
                continue;
            };
            entries.swap(next, at);
            entries[next].key = key;
            moved |= at != next;
            next += 1;
        }
        // The same keys keep their hashes; only the positions changed.
        if let Some(index) = self.index.as_mut().filter(|_| moved) {
            index.slots.fill(0);
            // SAFETY: the first `len` entries are initialized.
            let entries =
                unsafe { std::slice::from_raw_parts(self.entries.as_ptr(), self.len as usize) };
            for (pos, entry) in entries.iter().enumerate() {
                index.add(hash_of(entry.key), pos);
            }
        }
        next
    }

    /// Sets the value of `key`, which must not be nil.
    pub fn insert(&mut self, key: NykVal, val: NykVal) {
        match self.find(key) {
            // The key stays the one it has: it keeps a string's bytes alive.
            Some(pos) => self.entries_mut()[pos].val = val,
            None => {
                self.push(key, val);
            }
        }
    }

    /// Adds `key`, which must not be there yet, and returns its position.
    #[inline]
    pub fn push(&mut self, key: NykVal, val: NykVal) -> usize {
        let pos = self.len();
        if self.len == self.cap {
            self.reserve((pos * 2).max(4));
        }
        // SAFETY: there is room for one more.
        unsafe { self.entries.add(pos).write(Entry { key, val }) };
        self.len += 1;
        // An index stays when entries are removed, so it needs the new one too.
        if pos >= SMALL || self.index.is_some() {
            self.index_last();
        }
        pos
    }

    /// Adds the last entry to the index, making or growing it if need be.
    fn index_last(&mut self) {
        let pos = self.len() - 1;
        if let Some(index) = &mut self.index
            && self.len as usize * 4 <= index.slots.len() * 3
        {
            // SAFETY: the entry `push` has just written.
            index.add(hash_of(unsafe { self.entries.add(pos).read() }.key), pos);
            return;
        }
        let mut index = Index {
            slots: vec![0; (self.len() * 2).next_power_of_two()],
        };
        match &self.index {
            Some(old) => {
                for &slot in old.slots.iter().filter(|&&slot| slot != 0) {
                    index.add((slot >> 32) as u32, slot as u32 as usize - 1);
                }
                index.add(hash_of(self.entries()[pos].key), pos);
            }
            None => {
                for (pos, entry) in self.entries().iter().enumerate() {
                    index.add(hash_of(entry.key), pos);
                }
            }
        }
        self.index = Some(Box::new(index));
    }

    pub fn remove(&mut self, key: NykVal) -> Option<NykVal> {
        let pos = self.find(key)?;
        let val = self.entries()[pos].val;
        self.remove_at(pos);
        Some(val)
    }

    /// Removes the entry at `pos` and moves the last one there.
    fn remove_at(&mut self, pos: usize) {
        let last = self.len() - 1;
        let (gone, moved) = (self.entries()[pos], self.entries()[last]);
        if let Some(index) = &mut self.index {
            index.free(index.slot_of(hash_of(gone.key), pos));
            if pos != last {
                let slot = index.slot_of(hash_of(moved.key), last);
                index.slots[slot] = index.slots[slot] >> 32 << 32 | (pos as u64 + 1);
            }
        }
        self.entries_mut()[pos] = moved;
        self.len -= 1;
        if self.len == 0 {
            self.index = None;
        }
    }

    pub fn retain(&mut self, keep: impl Fn(NykVal, NykVal) -> bool) {
        // Backwards, as removing moves the last entry.
        for pos in (0..self.len()).rev() {
            let Entry { key, val } = self.entries()[pos];
            if !keep(key, val) {
                self.remove_at(pos);
            }
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
        self.index = None;
    }

    /// Adds the entries of `other` to this one, which has none.
    pub fn extend_from(&mut self, other: &Fields) {
        for (key, val) in other.iter() {
            self.push(key, val);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(n: usize) -> NykVal {
        NykVal::string(format!("key{n}").as_bytes())
    }

    #[test]
    fn agrees_with_a_map() {
        let mut fields = Fields::default();
        let mut model = std::collections::BTreeMap::new();
        // A small generator, so that a failure repeats.
        let mut state = 7u64;
        for step in 0..60_000 {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1);
            let n = (state >> 40) as usize % if step < 30_000 { 12 } else { 700 };
            // A new string each time: found by content, not by pointer.
            let key = if n.is_multiple_of(3) {
                NykVal::int(n as i64)
            } else {
                text(n)
            };
            if state >> 62 == 0 {
                assert_eq!(fields.remove(key), model.remove(&n));
            } else {
                fields.insert(key, NykVal::int(step));
                model.insert(n, NykVal::int(step));
            }
            assert_eq!(fields.len(), model.len());
            let other = (state >> 20) as usize % 700;
            let key = if other.is_multiple_of(3) {
                NykVal::int(other as i64)
            } else {
                text(other)
            };
            assert_eq!(fields.get(key), model.get(&other).copied());
        }
        let copy = fields.clone();
        fields.retain(|_, val| val.raw % 2 == 0);
        model.retain(|_, val| val.raw % 2 == 0);
        assert_eq!(fields.len(), model.len());
        for (&n, &val) in &model {
            let key = if n.is_multiple_of(3) {
                NykVal::int(n as i64)
            } else {
                text(n)
            };
            assert_eq!(fields.get(key), Some(val));
            assert_eq!(copy.get(key), Some(val));
        }
        fields.clear();
        assert!(fields.is_empty() && fields.get(text(1)).is_none());
    }

    #[test]
    fn arranged_keys_come_first_in_their_order() {
        let keys: Vec<NykVal> = (0..12).map(text).collect();
        for count in [3, 12] {
            let mut fields = Fields::default();
            // Backwards, with a key that is not arranged in between and
            // the second key missing.
            for n in (0..count).rev().filter(|&n| n != 1) {
                fields.insert(text(n), NykVal::int(n as i64));
                if n == count - 1 {
                    fields.insert(NykVal::int(-1), NykVal::int(-1));
                }
            }
            assert_eq!(fields.arrange(keys[..count].iter().copied()), count - 1);
            let order: Vec<NykVal> = fields.iter().map(|(key, _)| key).collect();
            let expected: Vec<NykVal> = keys[..count]
                .iter()
                .copied()
                .filter(|&key| key != keys[1])
                .chain([NykVal::int(-1)])
                .collect();
            // The very keys given, so that comparing pointers finds them.
            assert_eq!(order, expected);
            // An index, which twelve entries have, still finds every one.
            for n in (0..count).filter(|&n| n != 1) {
                assert_eq!(fields.get(text(n)), Some(NykVal::int(n as i64)));
            }
            assert_eq!(fields.get(NykVal::int(-1)), Some(NykVal::int(-1)));
            assert_eq!(fields.get(text(1)), None);
            assert_eq!(fields.remove(text(0)), Some(NykVal::int(0)));
            assert_eq!(
                fields.get(text(count - 1)),
                Some(NykVal::int(count as i64 - 1))
            );
        }
    }

    #[test]
    fn a_site_follows_its_name() {
        let (a, b) = (NykVal::static_str(c"a"), NykVal::static_str(c"b"));
        let mut fields = Fields::default();
        fields.insert(NykVal::string(b"b"), NykVal::int(1));
        fields.insert(NykVal::string(b"a"), NykVal::int(2));
        let mut site = 0;
        assert_eq!(fields.find_name(a, &mut site), Some(&mut NykVal::int(2)));
        assert_eq!(site, 1);
        assert_eq!(fields.iter().nth(1).map(|(key, _)| key), Some(a));
        // `a` moves to the place of the removed entry.
        fields.remove(b);
        assert_eq!(fields.find_name(a, &mut site), Some(&mut NykVal::int(2)));
        assert_eq!(site, 0);
        assert_eq!(fields.find_name(b, &mut site), None);
    }
}
