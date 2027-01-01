//! Where the memory of a heap comes from and goes back to: [`Pages`], one per heap, together with the table of the types stored in it.
#[cfg(any(not(mapped), miri))]
use alloc::alloc::{alloc, dealloc};
use alloc::sync::Arc;
use core::alloc::Layout;
use core::ptr::NonNull;
#[cfg(all(mapped, not(miri)))]
use core::sync::atomic::AtomicU64;
use core::sync::atomic::{AtomicUsize, Ordering};
#[cfg(all(filed, not(miri)))]
use std::io;

use crate::layout::BLOCK;
#[cfg(all(mapped, not(miri)))]
use crate::queue::{Injector, Steal};
#[cfg(all(mapped, not(miri)))]
use crate::segment::Segment;
use crate::sync::Memory;
use crate::types::Types;

/// Memory becomes usable by this much at a time (Linux, macOS and Windows)
#[cfg(all(mapped, not(miri)))]
const CHUNK: usize = PER_WORD * BLOCK;
/// Blocks per word of [`Pages::used`]: a chunk
#[cfg(all(mapped, not(miri)))]
const PER_WORD: usize = u64::BITS as usize;
/// Blocks at the start that hold no objects: room for a description of the heap
#[cfg(all(mapped, not(miri)))]
const RESERVED: u64 = (1 << RESERVED_BLOCKS) - 1;
/// As many as the file of a [`Segment`] needs for its head, in whole [mapping units](Segment)
#[cfg(all(mapped, not(miri)))]
pub const RESERVED_BLOCKS: usize = 2;
/// Runs of at least this many blocks give their memory back when freed; the allocator of the system keeps smaller ones as well, as they are soon used again
#[cfg(all(mapped, not(miri)))]
const DISCARD: usize = 64 * 1024 / BLOCK;

/// Where heap memory comes from and goes back to (one per heap).
///
/// Linux, macOS and Windows: the heap is one stretch of memory. Its addresses are reserved at the start, memory is taken as it is needed, by [`CHUNK`]s, and everything in the heap lies in runs of whole
/// blocks: single blocks for small objects, longer runs for large objects and the handle table. A bitmap says which blocks are taken; taking and freeing a run are a few atomic operations on it.
///
/// Single blocks are pooled. Returned ones go to the warm pool first and keep their memory (the next round probably needs as many blocks, so giving it back and faulting it in again would be wasted);
/// only when the warm pool is full (cap: see [`Pages::set_warm_cap`]) is it given back to the system and the block goes to the cold pool.
/// The whole stretch is unmapped when the heap is dropped. Other platforms and Miri use the global allocator.
pub struct Pages {
    pub types: Types,
    /// The number of the heap
    #[cfg(any(not(mapped), miri))]
    id: u32,
    /// Blocks in use ([`Pages::held`])
    held: AtomicUsize,
    #[cfg(all(mapped, not(miri)))]
    memory: Segment,
    /// One bit per block of the stretch: taken (by a pool or a run)
    #[cfg(all(mapped, not(miri)))]
    used: Used,
    /// Chunks that are usable, from the start of the stretch
    #[cfg(all(mapped, not(miri)))]
    grown: AtomicUsize,
    /// The first word of `used` worth looking at for a free block; those before it are most likely full
    #[cfg(all(mapped, not(miri)))]
    first_free: AtomicUsize,
    /// Free blocks (addresses) without physical memory (newly cut or discarded)
    #[cfg(all(mapped, not(miri)))]
    free: Injector<usize>,
    /// Free blocks (addresses) whose memory is kept
    #[cfg(all(mapped, not(miri)))]
    warm: Injector<usize>,
    /// Blocks in the warm pool (may briefly overcount: incremented before pushing)
    #[cfg(all(mapped, not(miri)))]
    warm_len: AtomicUsize,
    /// At most this many blocks kept warm
    #[cfg(all(mapped, not(miri)))]
    warm_cap: AtomicUsize,
}

impl Pages {
    /// Blocks in use, one by one or in runs.
    pub fn held(&self) -> usize {
        self.held.load(Ordering::Relaxed)
    }

    /// A block: [`BLOCK`] bytes aligned to their size, with any contents.
    pub fn take(&self) -> NonNull<u8> {
        let block = self.take_block().unwrap_or_else(|| alloc::alloc::handle_alloc_error(core::alloc::Layout::new::<[u8; BLOCK]>()));
        self.held.fetch_add(1, Ordering::Relaxed);
        block
    }

    /// `bytes` bytes for one large object or table, at the start of a run of blocks, with any contents. None when there is no memory for it.
    pub fn take_run(&self, bytes: usize) -> Option<NonNull<u8>> {
        let run = self.claim_run(bytes.div_ceil(BLOCK))?;
        self.held.fetch_add(bytes.div_ceil(BLOCK), Ordering::Relaxed);
        Some(run)
    }

    /// SAFETY (caller): `p` comes from [`Pages::take_run`] of this object with the same `bytes`, and is never used again.
    pub unsafe fn give_run(&self, p: NonNull<u8>, bytes: usize) {
        self.held.fetch_sub(bytes.div_ceil(BLOCK), Ordering::Relaxed);
        // SAFETY: see above
        unsafe { self.free_run(p, bytes.div_ceil(BLOCK)) };
    }

    /// SAFETY (caller): `block` comes from [`Pages::take`] of this object and is never used again.
    pub unsafe fn give(&self, block: NonNull<u8>) {
        self.held.fetch_sub(1, Ordering::Relaxed);
        // SAFETY: see above
        unsafe { self.give_block(block) };
    }
}

#[cfg(all(mapped, not(miri)))]
struct Used(alloc::boxed::Box<[AtomicU64]>);

#[cfg(all(mapped, not(miri)))]
impl Default for Used {
    fn default() -> Self {
        // SAFETY: all zeros is a valid AtomicU64
        let words: alloc::boxed::Box<[AtomicU64]> = unsafe { alloc::boxed::Box::new_zeroed_slice(Segment::MOST / CHUNK).assume_init() };
        words[0].store(RESERVED, Ordering::Relaxed);
        Self(words)
    }
}

#[cfg(all(mapped, not(miri)))]
impl Used {
    /// The first `n` bits (at most a word).
    fn mask(n: usize) -> u64 {
        if n >= PER_WORD { u64::MAX } else { (1 << n) - 1 }
    }

    /// Where the first run of `n` ones in `free` begins (`n` from 1 to 64).
    fn run(free: u64, n: usize) -> Option<u32> {
        let (mut starts, mut len) = (free, 1);
        // A one in `starts` is the beginning of `len` ones in `free`
        while len < n {
            let more = len.min(n - len);
            starts &= starts >> more;
            len += more;
        }
        (starts != 0).then(|| starts.trailing_zeros())
    }

    /// Take `n` adjacent blocks (less than a word of them) in word `w`.
    fn claim_in(&self, w: usize, n: usize) -> Option<usize> {
        let mut word = self.0[w].load(Ordering::Relaxed);
        loop {
            let at = Self::run(!word, n)?;
            match self.0[w].compare_exchange_weak(word, word | Self::mask(n) << at, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return Some(w * PER_WORD + at as usize),
                Err(now) => word = now,
            }
        }
    }

    /// Take `n` blocks (a word of them or more) from the start of word `w` on; nothing is taken when one of the words needed is not free.
    fn claim_words(&self, w: usize, n: usize) -> Option<usize> {
        let part = |k: usize| Self::mask(n - k * PER_WORD);
        for k in 0..n.div_ceil(PER_WORD) {
            // Whole words, so that two that want the same words meet at the first of them
            if self.0[w + k].compare_exchange(0, part(k), Ordering::AcqRel, Ordering::Relaxed).is_err() {
                for back in 0..k {
                    self.0[w + back].fetch_and(!part(back), Ordering::AcqRel);
                }
                return None;
            }
        }
        Some(w * PER_WORD)
    }

    /// Take `n` adjacent blocks among the words `from..to`.
    fn claim(&self, from: usize, to: usize, n: usize) -> Option<usize> {
        let words = n.div_ceil(PER_WORD);
        let last = (to + 1).checked_sub(words)?;
        (from..last).find_map(|w| if n < PER_WORD { self.claim_in(w, n) } else { self.claim_words(w, n) })
    }

    fn free(&self, first: usize, n: usize) {
        let mut at = first;
        while at < first + n {
            let (w, bit) = (at / PER_WORD, at % PER_WORD);
            let here = (first + n - at).min(PER_WORD - bit);
            self.0[w].fetch_and(!(Self::mask(here) << bit), Ordering::AcqRel);
            at += here;
        }
    }
}

#[cfg(all(mapped, not(miri)))]
impl Pages {
    /// A new heap's, in `memory`.
    pub fn new(memory: Segment) -> Self {
        Self { types: Types::default(), held: AtomicUsize::new(0), memory, used: Used::default(), grown: AtomicUsize::new(0), first_free: AtomicUsize::new(0), free: Injector::new(), warm: Injector::new(), warm_len: AtomicUsize::new(0), warm_cap: AtomicUsize::new(0) }
    }

    /// In memory of its own.
    pub fn anonymous(id: u32) -> Self {
        Self::new(Segment::anonymous(id).unwrap_or_else(|_| alloc::alloc::handle_alloc_error(Layout::new::<[u8; BLOCK]>())))
    }

    /// The memory has a heap in it already, whose `runs` of blocks (the first, and how many) are in use, all before block `end`; `held` of the blocks are objects'. False when two of them overlap or one is somewhere else.
    #[cfg(all(filed, not(miri)))]
    pub fn occupy(&mut self, runs: impl IntoIterator<Item = (usize, usize)>, held: usize, end: usize) -> io::Result<bool> {
        let chunks = end.div_ceil(PER_WORD);
        if chunks * CHUNK > self.memory.size() {
            return Ok(false);
        }
        self.memory.commit(end * BLOCK, chunks * CHUNK - end * BLOCK)?;
        *self.grown.get_mut() = chunks;
        for (first, n) in runs {
            if n == 0 || first.checked_add(n).is_none_or(|to| to > end) {
                return Ok(false);
            }
            for i in first..first + n {
                let word = self.used.0[i / PER_WORD].get_mut();
                if *word & 1 << (i % PER_WORD) != 0 {
                    return Ok(false);
                }
                *word |= 1 << (i % PER_WORD);
            }
        }
        *self.held.get_mut() = held;
        Ok(true)
    }

    pub fn id(&self) -> u32 {
        self.memory.id()
    }

    #[cfg(all(filed, not(miri)))]
    pub fn memory(&self) -> &Segment {
        &self.memory
    }

    /// The number of the block at `p`.
    pub fn index(&self, p: NonNull<u8>) -> usize {
        (p.addr().get() - self.memory.base().addr().get()) / BLOCK
    }

    fn steal(pool: &Injector<usize>) -> Option<NonNull<u8>> {
        loop {
            match pool.steal() {
                Steal::Success(addr) => return NonNull::new(core::ptr::with_exposed_provenance_mut(addr)),
                Steal::Retry => {}
                Steal::Empty => return None,
            }
        }
    }

    pub fn block(&self, i: usize) -> NonNull<u8> {
        // SAFETY: block i lies in the stretch
        unsafe { self.memory.base().add(i * BLOCK) }
    }

    /// `n` adjacent blocks; the index of the first. None when the stretch or the system's memory is used up.
    fn claim(&self, n: usize) -> Option<usize> {
        loop {
            let grown = self.grown.load(Ordering::Acquire);
            let from = self.first_free.load(Ordering::Relaxed);
            if let Some(i) = self.used.claim(from, grown, n) {
                // Only single words are followed up: a long run says nothing about the words it passed over
                if self.used.0[from].load(Ordering::Relaxed) == u64::MAX {
                    let _ = self.first_free.compare_exchange(from, from + 1, Ordering::Relaxed, Ordering::Relaxed);
                }
                return Some(i);
            }
            // Before growing, also look where nothing was expected
            if from > 0
                && let Some(i) = self.used.claim(0, grown, n)
            {
                self.first_free.fetch_min(i / PER_WORD, Ordering::Relaxed);
                return Some(i);
            }
            // The first chunk begins with the reserved blocks, so a run that needs a whole word starts behind it
            let from = if grown == 0 && n > PER_WORD - RESERVED.count_ones() as usize { 1 } else { grown };
            let to = from + n.div_ceil(PER_WORD);
            if to * CHUNK > self.memory.size() {
                return None;
            }
            self.memory.commit(grown * CHUNK, (to - grown) * CHUNK).ok()?;
            // Whoever is first; the others made the same memory usable, which does no harm
            let _ = self.grown.compare_exchange(grown, to, Ordering::AcqRel, Ordering::Relaxed);
        }
    }

    fn take_block(&self) -> Option<NonNull<u8>> {
        if let Some(p) = Self::steal(&self.warm) {
            self.warm_len.fetch_sub(1, Ordering::Relaxed);
            return Some(p);
        }
        if let Some(p) = Self::steal(&self.free) {
            self.memory.reuse(p, BLOCK);
            return Some(p);
        }
        let Some(first) = self.claim(PER_WORD) else {
            // No whole chunk is left: single blocks between the runs
            return self.claim(1).map(|i| self.block(i));
        };
        for i in 1..PER_WORD {
            self.free.push(self.block(first + i).as_ptr().expose_provenance());
        }
        Some(self.block(first))
    }

    unsafe fn give_block(&self, p: NonNull<u8>) {
        if self.warm_len.fetch_add(1, Ordering::Relaxed) < self.warm_cap.load(Ordering::Relaxed) {
            self.warm.push(p.as_ptr().expose_provenance());
            return;
        }
        self.warm_len.fetch_sub(1, Ordering::Relaxed);
        self.cool(p);
    }

    /// Give the memory of an unused block back to the system and put the block in the cold pool.
    fn cool(&self, p: NonNull<u8>) {
        // SAFETY: the block is unused, and blocks never rely on their contents
        unsafe { self.memory.discard(p, BLOCK) };
        self.free.push(p.as_ptr().expose_provenance());
    }

    /// Keep at most `cap` blocks warm; the excess goes back to the system now. `usize::MAX`: give nothing back (when everything is about to be unmapped).
    pub fn set_warm_cap(&self, cap: usize) {
        self.warm_cap.store(cap, Ordering::Relaxed);
        while self.warm_len.load(Ordering::Relaxed) > cap {
            let Some(p) = Self::steal(&self.warm) else {
                break;
            };
            self.warm_len.fetch_sub(1, Ordering::Relaxed);
            self.cool(p);
        }
    }

    fn claim_run(&self, n: usize) -> Option<NonNull<u8>> {
        let p = self.block(self.claim(n)?);
        if n >= DISCARD {
            self.memory.reuse(p, n * BLOCK);
        }
        Some(p)
    }

    unsafe fn free_run(&self, p: NonNull<u8>, n: usize) {
        if n >= DISCARD {
            // SAFETY: from claim_run, and not used any more
            unsafe { self.memory.discard(p, n * BLOCK) };
        }
        let first = self.index(p);
        self.used.free(first, n);
        self.first_free.fetch_min(first / PER_WORD, Ordering::Relaxed);
    }

    /// Give the memory of whole pages inside a block back to the system; they can be written again as they are. Does nothing on macOS, where that takes a call.
    /// SAFETY (caller): nothing in `[p, p + len)`, which lies in one block of this object, is still needed.
    #[cfg(target_os = "linux")]
    pub unsafe fn discard(&self, p: NonNull<u8>, len: usize) {
        // SAFETY: see above
        unsafe { self.memory.discard(p, len) };
    }
}

#[cfg(any(not(mapped), miri))]
#[expect(clippy::unused_self, reason = "same signatures as the mapped versions")]
impl Pages {
    fn layout(bytes: usize) -> Layout {
        Layout::from_size_align(bytes, BLOCK).expect("an object is far smaller than the address space")
    }

    pub fn anonymous(id: u32) -> Self {
        Self { types: Types::default(), id, held: AtomicUsize::new(0) }
    }

    pub fn id(&self) -> u32 {
        self.id
    }

    fn take_block(&self) -> Option<NonNull<u8>> {
        self.claim_run(1)
    }

    unsafe fn give_block(&self, p: NonNull<u8>) {
        // SAFETY: from take_block
        unsafe { self.free_run(p, 1) };
    }

    pub fn set_warm_cap(&self, _: usize) {}

    fn claim_run(&self, n: usize) -> Option<NonNull<u8>> {
        // SAFETY: the size is not zero
        NonNull::new(unsafe { alloc(Self::layout(n * BLOCK)) })
    }

    unsafe fn free_run(&self, p: NonNull<u8>, n: usize) {
        // SAFETY: from claim_run, with the same layout
        unsafe { dealloc(p.as_ptr(), Self::layout(n * BLOCK)) };
    }
}

/// Tables that objects point into are in the heap's memory.
impl Memory for Arc<Pages> {
    /// A block of the cells of [`crate::handle::RootTable`]: a flag and a pointer
    const FIRST: usize = BLOCK / (2 * size_of::<usize>());
    const WHOLESALE: bool = cfg!(all(mapped, not(miri)));

    fn take(&self, layout: Layout) -> NonNull<u8> {
        // Not among the blocks held: what the collector needs for itself is not what the program takes
        self.claim_run(layout.size().div_ceil(BLOCK)).unwrap_or_else(|| alloc::alloc::handle_alloc_error(layout))
    }

    unsafe fn give(&self, p: NonNull<u8>, layout: Layout) {
        // SAFETY: see the trait
        unsafe { self.free_run(p, layout.size().div_ceil(BLOCK)) };
    }
}

#[cfg(all(test, mapped, not(miri)))]
#[path = "../tests/unit/pages.rs"]
mod tests;
