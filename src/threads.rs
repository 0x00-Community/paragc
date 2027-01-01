//! The threads of a heap, with `std`.
//!
//! A resident thread pool for collection: the heap's first collection starts `threads − 1` worker threads that live until the heap is dropped; the calling thread itself is worker 0.
//!
//! - Dispatch: write the job and the caller first, then advance one atomic word ("generation + number of participants this round") by one generation, waking only the participating workers
//! - Idle workers spin with backoff (crossbeam `Backoff`) and then `thread::park` (a futex, not a lock), so no CPU is wasted
//! - When every participant is done, the last one wakes the caller; a panic in a worker is re-raised in the caller
use alloc::boxed::Box;
use alloc::format;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::any::Any;
use core::cell::UnsafeCell;
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, AtomicUsize, Ordering, fence};
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::thread::{self, JoinHandle, Thread};

use crossbeam_utils::{Backoff, CachePadded};

use crate::layout::threads_for;
use crate::queue::{Injector, Steal};
use crate::sync::{PerWorker, SegVec};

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

impl Panics {
    /// As [`Panics::raise`], when nothing else panics: a second panic would end the process.
    pub fn raise_at_end(&self) {
        if !thread::panicking() {
            self.raise();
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

/// Does `work`, then `after` whether `work` panicked or not.
pub fn and_then<S: ?Sized, R>(state: &mut S, work: impl FnOnce(&mut S) -> R, after: impl FnOnce(&mut S)) -> R {
    let done = catch_unwind(AssertUnwindSafe(|| work(state)));
    after(state);
    done.unwrap_or_else(|e| resume_unwind(e))
}
