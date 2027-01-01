//! Concurrency primitives: the append-only segmented vector [`SegVec`], a place for each worker of a round ([`PerWorker`]), and the threads that collect, [`Pool`]: those of `threads.rs` with `std`,
//! the caller alone without (`alone.rs`).
use alloc::vec::Vec;
use core::alloc::Layout;
use core::cell::UnsafeCell;
use core::mem::{MaybeUninit, needs_drop};
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU32, AtomicUsize, Ordering};

use crossbeam_utils::CachePadded;

#[cfg(not(feature = "std"))]
pub use crate::alone::{Bell, Panics, Pool, Team, and_then};
use crate::queue::{Injector, Steal};
#[cfg(feature = "std")]
pub use crate::threads::{Bell, Panics, Pool, Team, and_then};

/// A place for each worker id, which only that worker's thread touches during a round, and the calling thread between rounds.
pub struct PerWorker<T>(Vec<CachePadded<UnsafeCell<Option<T>>>>);

// SAFETY: a place is used by one thread at a time (see `take` and `put`), and rounds begin and end with synchronization
unsafe impl<T: Send> Sync for PerWorker<T> {}

impl<T> Default for PerWorker<T> {
    fn default() -> Self {
        Self(Vec::new())
    }
}

impl<T> FromIterator<T> for PerWorker<T> {
    fn from_iter<I: IntoIterator<Item = T>>(iter: I) -> Self {
        Self(iter.into_iter().map(|v| CachePadded::new(UnsafeCell::new(Some(v)))).collect())
    }
}

impl<T> PerWorker<T> {
    #[cfg(feature = "std")]
    pub fn empty(workers: usize) -> Self {
        Self((0..workers).map(|_| CachePadded::new(UnsafeCell::new(None))).collect())
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// What is in the place of worker `me`; None when it was taken, or there is no such place. SAFETY (caller): this is the thread of worker `me`, or no round is on.
    pub unsafe fn take(&self, me: usize) -> Option<T> {
        // SAFETY: see above
        self.0.get(me).and_then(|place| unsafe { (*place.get()).take() })
    }

    /// SAFETY (caller): as for [`PerWorker::take`].
    pub unsafe fn put(&self, me: usize, value: T) {
        // SAFETY: see above
        unsafe { *self.0[me].get() = Some(value) };
    }
}

impl<T> PerWorker<Vec<T>> {
    /// Move `items` to those in the place of worker `me`. SAFETY (caller): as for [`PerWorker::take`].
    pub unsafe fn add(&self, me: usize, items: &mut Vec<T>) {
        // SAFETY: see above
        unsafe { &mut *self.0[me].get() }.get_or_insert_default().append(items);
    }
}

/// Where the segments of a [`SegVec`] come from.
pub trait Memory {
    /// Capacity of the first segment (a power of two); each later segment doubles
    const FIRST: usize;
    /// Everything taken goes at once with the memory itself, so nothing need be given back before
    const WHOLESALE: bool;

    /// Memory with any contents, aligned for a word.
    fn take(&self, layout: Layout) -> NonNull<u8>;

    /// SAFETY (caller): `p` comes from `take` of this memory with the same layout, and is never used again.
    unsafe fn give(&self, p: NonNull<u8>, layout: Layout);
}

/// The program's allocator.
#[derive(Default)]
pub struct Global;

impl Memory for Global {
    const FIRST: usize = 32;
    const WHOLESALE: bool = false;

    fn take(&self, layout: Layout) -> NonNull<u8> {
        // SAFETY: segments are not empty
        NonNull::new(unsafe { alloc::alloc::alloc(layout) }).unwrap_or_else(|| alloc::alloc::handle_alloc_error(layout))
    }

    unsafe fn give(&self, p: NonNull<u8>, layout: Layout) {
        // SAFETY: see the trait
        unsafe { alloc::alloc::dealloc(p.as_ptr(), layout) };
    }
}

/// Segment limit: with the capacities doubling, more than there can be cells
const SEGMENTS: usize = usize::BITS as usize - 5;

/// A cell: `turn` leaves 0 only after the value is written; readers only accept cells past that.
#[repr(C)]
struct Cell<T> {
    /// 1 once written, and one more each time what it stands for ends ([`SegVec::renew`])
    turn: AtomicU32,
    value: UnsafeCell<MaybeUninit<T>>,
}

/// An append-only segmented vector: segments never move once allocated, so element addresses are stable and `push` can run alongside reads without locks.
pub struct SegVec<T, M: Memory = Global> {
    memory: M,
    segments: [AtomicPtr<Cell<T>>; SEGMENTS],
    /// Cells handed out (including ones not yet written)
    len: AtomicUsize,
}

// SAFETY: a cell becomes visible to others only once written (turn's Release / Acquire); after that only &T is given out
unsafe impl<T: Send + Sync, M: Memory + Sync> Sync for SegVec<T, M> {}
// SAFETY: the elements move with the container
unsafe impl<T: Send, M: Memory + Send> Send for SegVec<T, M> {}

impl<T, M: Memory + Default> Default for SegVec<T, M> {
    fn default() -> Self {
        Self::new_in(M::default())
    }
}

impl<T, M: Memory> SegVec<T, M> {
    pub fn new_in(memory: M) -> Self {
        Self { memory, segments: core::array::from_fn(|_| AtomicPtr::new(null_mut())), len: AtomicUsize::new(0) }
    }

    /// Put together again from what [`SegVec::segments`] and [`SegVec::len`] gave.
    /// SAFETY (caller): these are its segments, in `memory`, holding `len` elements that were written.
    #[cfg(all(filed, not(miri)))]
    pub unsafe fn restore(memory: M, segments: impl IntoIterator<Item = NonNull<u8>>, len: usize) -> Self {
        let mut vec = Self::new_in(memory);
        for (place, segment) in vec.segments.iter_mut().zip(segments) {
            *place.get_mut() = segment.as_ptr().cast();
        }
        *vec.len.get_mut() = len;
        vec
    }

    /// Where its segments are, and the bytes of each.
    #[cfg(all(filed, not(miri)))]
    pub fn segments(&self) -> impl Iterator<Item = (NonNull<u8>, usize)> {
        self.segments.iter().enumerate().map_while(|(k, segment)| Some((NonNull::new(segment.load(Ordering::Acquire))?.cast(), Self::layout(k).size())))
    }

    /// Capacity of segment `k`.
    fn capacity(k: usize) -> usize {
        M::FIRST << k
    }

    /// The memory of segment `k`.
    pub fn layout(k: usize) -> Layout {
        Layout::array::<Cell<T>>(Self::capacity(k)).expect("far less than the address space")
    }

    /// Index → (segment, index within the segment).
    fn locate(i: usize) -> (usize, usize) {
        let j = i + M::FIRST;
        let k = (usize::BITS - 1 - j.leading_zeros()) as usize - M::FIRST.trailing_zeros() as usize;
        (k, j - Self::capacity(k))
    }

    /// Segment `k`, allocating it if missing (when two threads allocate at once the loser frees its own).
    fn segment(&self, k: usize) -> *mut Cell<T> {
        let seg = self.segments[k].load(Ordering::Acquire);
        if !seg.is_null() {
            return seg;
        }
        let memory = self.memory.take(Self::layout(k));
        let fresh = memory.cast::<Cell<T>>().as_ptr();
        for i in 0..Self::capacity(k) {
            // SAFETY: just taken, with room for that many cells
            unsafe { fresh.add(i).write(Cell { turn: AtomicU32::new(0), value: UnsafeCell::new(MaybeUninit::uninit()) }) };
        }
        match self.segments[k].compare_exchange(null_mut(), fresh, Ordering::AcqRel, Ordering::Acquire) {
            Ok(_) => fresh,
            Err(won) => {
                // SAFETY: just taken and never handed out
                unsafe { self.memory.give(memory, Self::layout(k)) };
                won
            }
        }
    }

    fn cell(&self, i: usize) -> Option<&Cell<T>> {
        let (k, at) = Self::locate(i);
        let seg = self.segments.get(k)?.load(Ordering::Acquire);
        // SAFETY: a non-null segment has capacity(k) cells and at is in range; segments are not freed (except with &mut self)
        (!seg.is_null()).then(|| unsafe { &*seg.add(at) })
    }

    /// Append and return the index.
    pub fn push(&self, value: T) -> usize {
        let i = self.len.fetch_add(1, Ordering::AcqRel);
        let (k, at) = Self::locate(i);
        // SAFETY: the segment has capacity(k) cells; index i is written only by this thread
        let cell = unsafe { &*self.segment(k).add(at) };
        // SAFETY: as above; turn is still 0, nobody reads it
        unsafe { (*cell.value.get()).write(value) };
        cell.turn.store(1, Ordering::Release);
        i
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Element `i`; None if not fully written yet.
    pub fn get(&self, i: usize) -> Option<&T> {
        let cell = self.cell(i)?;
        // SAFETY: once turn is not 0 the value is initialized and never changes
        (cell.turn.load(Ordering::Acquire) != 0).then(|| unsafe { (*cell.value.get()).assume_init_ref() })
    }

    /// Which use of element `i` this is, from 1; 0 if there is none.
    pub fn turn(&self, i: usize) -> u32 {
        self.cell(i).map_or(0, |cell| cell.turn.load(Ordering::Acquire))
    }

    /// The use of element `i` ends, and [`SegVec::turn`] never says the same of it again. Whether there can be another: after the last turn there is none.
    /// Only one thread at a time may do this to an element, which was written.
    pub fn renew(&self, i: usize) -> bool {
        self.cell(i).is_some_and(|cell| {
            let next = cell.turn.load(Ordering::Relaxed).saturating_add(1);
            cell.turn.store(next, Ordering::Release);
            next < u32::MAX
        })
    }

    /// Elements already written (skipping ones still being written).
    pub fn iter(&self) -> impl Iterator<Item = &T> {
        (0..self.len()).filter_map(|i| self.get(i))
    }

    /// With exclusive access, take all elements and leave the container empty (segments are kept for reuse).
    pub fn take(&mut self) -> Vec<T> {
        let n = core::mem::replace(self.len.get_mut(), 0);
        let mut out = Vec::with_capacity(n);
        for i in 0..n {
            let (k, at) = Self::locate(i);
            let seg = *self.segments[k].get_mut();
            // SAFETY: exclusive: every push has returned and the first n cells are written
            let cell = unsafe { &mut *seg.add(at) };
            *cell.turn.get_mut() = 0;
            // SAFETY: it was written; once taken here turn is 0, so it is not read or dropped again
            out.push(unsafe { cell.value.get_mut().assume_init_read() });
        }
        out
    }
}

impl<T, M: Memory> Extend<T> for SegVec<T, M> {
    fn extend<I: IntoIterator<Item = T>>(&mut self, iter: I) {
        for v in iter {
            self.push(v);
        }
    }
}

impl<T, M: Memory> Drop for SegVec<T, M> {
    fn drop(&mut self) {
        if needs_drop::<T>() {
            drop(self.take());
        }
        if M::WHOLESALE {
            return;
        }
        for (k, segment) in self.segments.iter_mut().enumerate() {
            if let Some(p) = NonNull::new(*segment.get_mut()) {
                // SAFETY: from `segment()`, and its elements were all taken
                unsafe { self.memory.give(p.cast(), Self::layout(k)) };
            }
        }
    }
}

/// Empty a queue.
pub fn drain<T>(queue: &Injector<T>) -> Vec<T> {
    let mut out = Vec::new();
    loop {
        match queue.steal() {
            Steal::Success(v) => out.push(v),
            Steal::Retry => {}
            Steal::Empty => return out,
        }
    }
}

#[cfg(all(test, feature = "std"))]
#[path = "../tests/unit/bell.rs"]
mod bell;

#[cfg(all(test, feature = "std"))]
#[path = "../tests/unit/turns.rs"]
mod turns;
