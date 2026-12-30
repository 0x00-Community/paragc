//! Concurrency primitives: the collector thread [`Pool`], the append-only segmented vector [`SegVec`].
//!
//! A resident thread pool for collection: the heap's first collection starts `threads − 1` worker threads that live until the heap is dropped; the calling thread itself is worker 0.
//!
//! - Dispatch: write the job and the caller first, then advance one atomic word ("generation + number of participants this round") by one generation, waking only the participating workers
//! - Idle workers spin with backoff (crossbeam `Backoff`) and then `thread::park` (a futex, not a lock), so no CPU is wasted
//! - When every participant is done, the last one wakes the caller; a panic in a worker is re-raised in the caller
//!
//! [`PerWorker`]: a place for each worker of a round.
use core::any::Any;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::mem::{MaybeUninit, needs_drop};
use core::num::NonZeroUsize;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, AtomicUsize, Ordering, fence};
use std::alloc::Layout;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;
use std::thread::{self, JoinHandle, Thread};

use crossbeam_deque::{Injector, Steal};
use crossbeam_utils::{Backoff, CachePadded};

use crate::layout::threads_for;

/// Low bits of the job word: the number of participants this round (including the caller)
const ACTIVE_BITS: u32 = 16;
const ACTIVE_MASK: u64 = (1 << ACTIVE_BITS) - 1;
/// The job word grows by this much per generation
const GENERATION: u64 = 1 << ACTIVE_BITS;

/// One round's job: a type-erased `&dyn Fn(worker id)`, valid only while [`Pool::run`] waits.
type Job = *const (dyn Fn(usize) + Sync);

struct Shared {
    /// Generation in the high bits, participants in the low bits; workers read both at once, so they agree
    task: CachePadded<AtomicU64>,
    /// Workers not yet done this round (excluding the caller)
    remaining: CachePadded<AtomicUsize>,
    job: UnsafeCell<Job>,
    /// This round's caller (the last worker to finish wakes it)
    caller: UnsafeCell<Option<Thread>>,
    /// A worker panicked this round
    panicked: AtomicBool,
    /// A [`Team`] of more than the caller exists (concurrent marking and concurrent sweeping may arrive from different threads at once)
    busy: AtomicBool,
    stop: AtomicBool,
}

// SAFETY: job / caller are written only when no worker reads them (the previous round is fully done and the next generation not yet published); the rest are atomics
unsafe impl Sync for Shared {}
// SAFETY: as above
unsafe impl Send for Shared {}

impl Shared {
    fn task(&self) -> (u64, usize) {
        let word = self.task.load(Ordering::Acquire);
        (word & !ACTIVE_MASK, usize::try_from(word & ACTIVE_MASK).unwrap_or(usize::MAX))
    }

    /// Main loop of worker `me`, started in generation `seen`: however late it gets here, it misses no round after that.
    fn serve(&self, me: usize, mut seen: u64) {
        loop {
            let (generation, active) = self.wait(seen);
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            seen = generation;
            if me >= active {
                continue;
            }
            // SAFETY: the caller waits until every worker of this round is done, so the closure behind job is alive and unchanged
            let job = unsafe { &**self.job.get() };
            if catch_unwind(AssertUnwindSafe(|| job(me))).is_err() {
                self.panicked.store(true, Ordering::Release);
            }
            // Copy the caller before decrementing: the moment the count reaches 0 the caller may return, start the next round and overwrite caller
            // SAFETY: this worker has not decremented yet, the round is not done, the caller does not change caller
            let caller = unsafe { (*self.caller.get()).clone() };
            if self.remaining.fetch_sub(1, Ordering::AcqRel) == 1
                && let Some(caller) = caller
            {
                // The caller may already be gone; an extra unpark is harmless
                caller.unpark();
            }
        }
    }

    /// Wait until the generation is not `seen` (or we must stop).
    fn wait(&self, seen: u64) -> (u64, usize) {
        let backoff = Backoff::new();
        loop {
            let task = self.task();
            if task.0 != seen || self.stop.load(Ordering::Acquire) {
                return task;
            }
            if backoff.is_completed() {
                thread::park();
            } else {
                backoff.snooze();
            }
        }
    }
}

pub struct Pool {
    shared: Arc<Shared>,
    /// Those started so far; more are only by a [`Team`] that has the pool to itself
    workers: SegVec<JoinHandle<()>>,
    /// The most threads (including the caller)
    threads: usize,
}

impl Pool {
    /// At most `threads − 1` workers, each started when there is first work for it ([`Pool::team`]): many heaps never need them all.
    pub fn new(threads: NonZeroUsize) -> Self {
        let shared = Arc::new(Shared {
            task: CachePadded::new(AtomicU64::new(0)),
            remaining: CachePadded::new(AtomicUsize::new(0)),
            job: UnsafeCell::new(core::ptr::null::<fn(usize)>() as Job),
            caller: UnsafeCell::new(None),
            panicked: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            stop: AtomicBool::new(false),
        });
        let most = usize::try_from(ACTIVE_MASK).unwrap_or(usize::MAX);
        Self { shared, workers: SegVec::default(), threads: threads.get().min(most) }
    }

    /// The threads for this much work (blocks + large objects), fewer when there is little. Missing ones are started; when the system has none to give the team has those there are.
    /// One team at a time has the pool: the work of whoever comes meanwhile is done by the caller alone, who need not wait.
    pub fn team(&self, units: usize) -> Team<'_> {
        let want = threads_for(units).clamp(1, self.threads);
        if want == 1 || self.shared.busy.swap(true, Ordering::Acquire) {
            return Team { pool: self, len: 1, _one: PhantomData };
        }
        while self.workers.len() + 1 < want && self.start(self.workers.len() + 1) {}
        let len = want.min(self.workers.len() + 1);
        if len == 1 {
            self.shared.busy.store(false, Ordering::Release);
        }
        Team { pool: self, len, _one: PhantomData }
    }

    /// Start worker `me`, between rounds; false when the system refuses.
    fn start(&self, me: usize) -> bool {
        let shared = self.shared.clone();
        let (seen, _) = shared.task();
        let Ok(worker) = thread::Builder::new().name(format!("paragc-{me}")).spawn(move || shared.serve(me, seen)) else { return false };
        self.workers.push(worker);
        true
    }

    /// The pool as it is: it starts no more threads.
    pub fn settled(mut self) -> Self {
        self.threads = self.workers.len() + 1;
        self
    }
}

/// The threads that do one piece of work, in as many rounds as it takes: the caller, and workers of a pool that nobody else has meanwhile.
pub struct Team<'p> {
    pool: &'p Pool,
    /// Threads (including the caller)
    len: usize,
    /// Rounds are run by one thread, one after the other
    _one: PhantomData<core::cell::Cell<()>>,
}

impl Team<'_> {
    pub fn len(&self) -> usize {
        self.len
    }

    /// Run `f(thread id)` once on each thread (ids 0..len, 0 is the caller) and collect the results by id.
    pub fn run<R: Send>(&self, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
        let n = self.len;
        if n == 1 {
            return vec![f(0)];
        }
        let results = PerWorker::empty(n);
        let job = |me: usize| {
            let result = f(me);
            // SAFETY: on the thread of worker `me`
            unsafe { results.put(me, result) };
        };
        let job: &(dyn Fn(usize) + Sync) = &job;
        let shared = &*self.pool.shared;
        // SAFETY: the previous round is fully done (one team at a time, one round at a time), so no worker reads job / caller now;
        // the erased lifetime is upheld by "return only after everyone is done" below
        #[expect(clippy::transmute_ptr_to_ptr, reason = "erasing the lifetime of a dyn cannot be done with as")]
        unsafe {
            *shared.job.get() = core::mem::transmute::<*const (dyn Fn(usize) + Sync + '_), Job>(job);
            *shared.caller.get() = Some(thread::current());
        }
        shared.panicked.store(false, Ordering::Relaxed);
        shared.remaining.store(n - 1, Ordering::Relaxed);
        let active = u64::try_from(n).unwrap_or(ACTIVE_MASK);
        let word = shared.task.load(Ordering::Relaxed);
        shared.task.store(((word & !ACTIVE_MASK) + GENERATION) | active, Ordering::Release);
        for w in self.pool.workers.iter().take(n - 1) {
            w.thread().unpark();
        }
        let mine = catch_unwind(AssertUnwindSafe(|| job(0)));
        let backoff = Backoff::new();
        while shared.remaining.load(Ordering::Acquire) != 0 {
            if backoff.is_completed() {
                thread::park();
            } else {
                backoff.snooze();
            }
        }
        if let Err(e) = mine {
            resume_unwind(e);
        }
        assert!(!shared.panicked.load(Ordering::Acquire), "a collector thread panicked");
        // SAFETY: every worker is done
        (0..n).map(|me| unsafe { results.take(me) }.expect("every worker id wrote a result")).collect()
    }
}

impl Drop for Team<'_> {
    fn drop(&mut self) {
        if self.len > 1 {
            self.pool.shared.busy.store(false, Ordering::Release);
        }
    }
}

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
    fn empty(workers: usize) -> Self {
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

impl Drop for Pool {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Release);
        self.shared.task.fetch_add(GENERATION, Ordering::AcqRel);
        for w in self.workers.take() {
            w.thread().unpark();
            // A panic in a worker was already reported in run
            let _ = w.join();
        }
    }
}

/// Where threads wait for what others bring about. They look again a few times first and then sleep; whoever may have made it true rings.
#[derive(Default)]
pub struct Bell(Injector<Thread>);

impl Bell {
    /// Returns once `ready`. Whoever makes it true has to [`Bell::ring`] after that.
    pub fn wait(&self, ready: impl Fn() -> bool) {
        let backoff = Backoff::new();
        while !ready() {
            if !backoff.is_completed() {
                backoff.snooze();
                continue;
            }
            self.0.push(thread::current());
            // Either this thread sees what the other changed before it rang, or that one sees this thread on the list
            fence(Ordering::SeqCst);
            if ready() {
                return;
            }
            thread::park();
        }
    }

    /// Wake everybody who waits; they look again. Only those on the list now: whoever is not ready goes back on it, and one who comes later sees the change without being woken.
    pub fn ring(&self) {
        fence(Ordering::SeqCst);
        for _ in 0..self.0.len() {
            loop {
                match self.0.steal() {
                    Steal::Success(waiting) => waiting.unpark(),
                    Steal::Retry => continue,
                    Steal::Empty => return,
                }
                break;
            }
        }
    }
}

/// What a destructor panicked with while objects were finalized: the first is kept until the work around it is done, so nothing is left half swept and nobody waits for it in vain.
#[derive(Default)]
pub struct Panics(AtomicPtr<Payload>);

type Payload = Box<dyn Any + Send>;

impl Panics {
    /// Does `work`; when a destructor in it panics, that is noted and `work` called again to go on after the object it was at. So `work` has to have an object behind it before finalizing it.
    /// It goes around a loop rather than in it, so that objects are not caught one by one.
    pub fn through<R>(&self, mut work: impl FnMut() -> R) -> R {
        loop {
            match catch_unwind(AssertUnwindSafe(&mut work)) {
                Ok(done) => return done,
                Err(payload) => self.keep(payload),
            }
        }
    }

    fn keep(&self, payload: Payload) {
        let payload = Box::into_raw(Box::new(payload));
        // One that is not kept is leaked: dropping it could panic as well
        let _ = self.0.compare_exchange(null_mut(), payload, Ordering::AcqRel, Ordering::Relaxed);
    }

    /// The panic goes on here, if there was one.
    pub fn raise(&self) {
        let payload = self.0.swap(null_mut(), Ordering::AcqRel);
        if !payload.is_null() {
            // SAFETY: from Box::into_raw in `keep`; the swap gave it to this thread alone
            resume_unwind(*unsafe { Box::from_raw(payload) });
        }
    }
}

impl Drop for Panics {
    fn drop(&mut self) {
        if !self.0.get_mut().is_null() {
            // SAFETY: as in `raise`
            drop(unsafe { Box::from_raw(*self.0.get_mut()) });
        }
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
        NonNull::new(unsafe { std::alloc::alloc(layout) }).unwrap_or_else(|| std::alloc::handle_alloc_error(layout))
    }

    unsafe fn give(&self, p: NonNull<u8>, layout: Layout) {
        // SAFETY: see the trait
        unsafe { std::alloc::dealloc(p.as_ptr(), layout) };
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
    #[cfg(all(mapped, not(miri)))]
    pub unsafe fn restore(memory: M, segments: impl IntoIterator<Item = NonNull<u8>>, len: usize) -> Self {
        let mut vec = Self::new_in(memory);
        for (place, segment) in vec.segments.iter_mut().zip(segments) {
            *place.get_mut() = segment.as_ptr().cast();
        }
        *vec.len.get_mut() = len;
        vec
    }

    /// Where its segments are, and the bytes of each.
    #[cfg(all(mapped, not(miri)))]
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

#[cfg(test)]
#[path = "../tests/unit/bell.rs"]
mod bell;

#[cfg(test)]
#[path = "../tests/unit/turns.rs"]
mod turns;
