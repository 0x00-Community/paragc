//! The heap: [`Heap`], [`Scope`] and the allocation buffer [`Tlab`].
//!
//! A heap: several threads can [`Heap::scope`] at once (each bump-allocating on its own).
//!
//! Two ways to collect:
//! - [`Heap::collect`] (`&mut self`): the borrow rules exclude mutators, and marking + sweeping happen in this one call
//! - [`Heap::mark_concurrently`] (`&self`): one short handshake at the start (wait until no thread is inside a scope, snapshot the roots); afterwards mutators keep running while
//!   collector threads mark concurrently; on the mutator side, `Slot` writes go through a snapshot-at-the-beginning (SATB) write barrier and new objects are marked with this round (black allocation).
//!   The [`Heap::collect`] that follows only drains the grey objects gathered by the write barrier and then sweeps
//!
//! The handshake word: the top bit is the "start marking" request, the low bits count threads inside a scope. While the request is set, threads entering scope wait for it to clear.
use core::cell::Cell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::{NonZeroU32, NonZeroUsize};
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::alloc::Layout;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
use std::sync::Arc;

use crossbeam_deque::{Injector, Steal};
use crossbeam_utils::CachePadded;

use crate::Handle;
use crate::handle::{HandleInternal, Invariant, LOGGED, NO_HOLDER, REMEMBERED, RawSlot, RootTable, ScopeLocalInternal, Tag};
use crate::layout::Core;
use crate::layout::{BLOCK, Block, EVACUATE_LIVE, EVACUATE_MAX, EVACUATE_MIN, FRAG_DEN, FRAG_NUM, GRANULE, GROWTH, HEADER, Header, LARGE, LINE, MAX_EPOCH, MAX_OBJECT, MIN_SPARE_BLOCKS, MIN_TRIGGER, OVERFLOW_TRIES, WARM_CYCLES, YOUNG_COPY_DEN, YOUNG_COPY_NUM, YOUNG_PER_FULL, YOUNG_PER_FULL_RC};
use crate::mark::Marking;
use crate::pages::Pages;
use crate::snapshot::Snapshot;
use crate::storageunit::{ExternalCharge, Footprint, StorageUnits, SuEvent, SuTrigger, SuUsage};
use crate::sweep::{Large, Outcome, Releaser, Sink, Sweeper};
use crate::sync::{Bell, Panics, Pool, SegVec};
use crate::{ScopeLocal, Trace};

pub struct Heap<'heap> {
    /// The heap's brand: [`ScopeGlobal`]s and [`Weak`]s carry it, so they are used only with this heap
    _brand: PhantomData<Tag<'heap>>,
    /// Collect with at most this many threads
    /// Collector thread pool: threads start when a collection first needs them
    pool: Pool,
    /// Where threads wait for `gate` to change
    door: Bell,
    /// Raised at the end of a sweep
    panics: Panics,
    /// Marking began and did not end, because a `Trace` panicked: some objects are marked whose edges nobody followed. (Set as well while the heap is held for marking, when nobody can look)
    broken: AtomicBool,
    /// The epoch of the last completed marking (from 1; lines with older marks are free)
    epoch: u32,
    /// The epoch being marked concurrently; 0 = none
    marking: AtomicU32,
    /// The handshake word: the [`REQUEST`] bit + threads inside a scope
    gate: CachePadded<AtomicU64>,
    /// Grey queue: roots and old values recorded by the write barrier (concurrent marking spans several calls, so it lives in the heap)
    grey: Injector<usize>,
    /// Remembered set: addresses of slots written with young objects since the last collection (young collections start from these slots; cleared after any collection)
    remembered: Injector<usize>,
    /// Reference count log: counted slots written this round (each slot once per round)
    rc_log: Injector<usize>,
    /// Pending decrements (queued by the young collection's pause and processed in the background by sweep_concurrently)
    decs: Injector<usize>,
    /// Blocks in which objects were released in the background (lines recomputed at the start of the next pause)
    dirty: Injector<Block>,
    /// Reference counts are trustworthy: true after a stop-the-world full collection recounts; false once concurrent marking starts (black-allocated objects did not count their edges) until the next recount
    rc_valid: AtomicBool,
    /// Parity of the current count (flipped on recount, invalidating old counts at once; concurrent marking flips it at the handshake)
    rc_parity: AtomicBool,
    /// Objects black-allocated during concurrent marking (header addresses): marking never scans them, so their edges are counted at the end
    black: Injector<usize>,
    /// Roots counted in the previous round (decremented in this round, deferred)
    rc_roots: Vec<usize>,
    /// Young collections since the last full collection
    young_since_full: usize,
    /// The kind of the last collection
    last: Option<CollectionKind>,
    /// Young collections in total
    young_collections: u64,
    /// Collections so far (allocation buffers use it to tell whether they are stale)
    collections: u64,
    /// All blocks
    blocks: SegVec<Block>,
    /// Swept blocks with free lines (including empty ones); allocation buffers take from here first
    available: Injector<Block>,
    large: SegVec<Large>,
    /// The previous round's sweep (runs concurrently with mutators)
    sweeper: Sweeper,
    /// Finalization of dead objects runs in parallel on all collector threads (false: only on the thread calling collect / sweep); see [`Heap::set_parallel_drop`]
    parallel_drop: AtomicBool,
    /// How young collections move surviving young objects (a [`YoungEvacuation`] value)
    young_evacuation: AtomicU8,
    /// [`Heap::shrink`] in progress: this round's sweep keeps no spare empty blocks and gives free lines back to the system
    shrinking: AtomicBool,
    /// Where blocks come from (Drop gives every block back first, and only then is it unmapped)
    pages: Pages,
    roots: Arc<RootTable>,
    /// Weak table: slots of [`crate::Weak`] (not roots; every collection clears the unmarked ones after marking)
    weaks: Arc<RootTable>,
    /// Handle table: one entry per object allocated with [`Scope::alloc_handle`], holding its current header. [`crate::Handle`]s point at the entry, so moving the object
    /// rewrites only the entry. Entries are roots in young collections and in the snapshot of concurrent marking; full and group collections trace them through the handles held by objects,
    /// and entries whose object died are cleared and reused
    handles: RootTable,
    /// Bytes newly taken since the last collection (counted by blocks / large objects)
    allocated: AtomicUsize,
    /// Bytes newly charged outside the heap since the last collection ([`Heap::charge_external`]): they make a collection due as `allocated` does,
    /// but are kept apart from it because they are not blocks (spare and warm blocks follow `allocated`)
    external_allocated: AtomicUsize,
    /// What the heap takes ([`Heap::su_current`], [`Heap::used`]) and the hooks watching it ([`Heap::watch_su`]); its blocks are counted by [`Pages`]
    units: StorageUnits<'heap>,
    /// Bytes charged outside the heap when the last collection's sweep was done: the external bytes that survived it, for the growth policy
    external_live: AtomicUsize,
    /// Bytes newly taken since the last collection past which a collection is due ([`Heap::set_collect_threshold`]); [`AUTO_THRESHOLD`] for the growth policy of [`Heap::collect_if_needed`]
    threshold: AtomicUsize,
    /// The collect hook has not been called since the last collection ([`Heap::on_collect_needed`]); every collection arms it again
    collect_armed: AtomicBool,
    /// Called on the allocating thread when a collection becomes due, or on [`Heap::request_collect`] ([`Heap::on_collect_needed`])
    on_collect: Option<CollectHook<'heap>>,
    /// Blocks taken in each of the last [`WARM_CYCLES`] rounds (caps the warm pool of [`Pages`])
    recent: [usize; WARM_CYCLES],
    /// This collection was started by [`Heap::collect_if_needed`] (automatic, by allocation volume): only these keep a warm pool of [`Pages`]
    automatic: bool,
    /// Bytes taken before the last collection when it was a young collection (surviving young bytes after sweeping divided by it is the survival rate); 0 after a full collection
    young_allocated: usize,
    /// Blocks / bytes evacuated by the last collection
    evacuated: (usize, usize),
    /// An allocation buffer reused by [`Heap::scope`]
    spare: AtomicPtr<Tlab>,
}

/// Whether young collections move surviving young objects into compact blocks ([`Heap::set_young_evacuation`]).
///
/// Young collections do not scan old objects: the only edges from old objects to young ones are the remembered slots (recorded when a [`crate::Slot`] is written).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(u8)]
pub enum YoungEvacuation {
    /// Do not move: surviving young objects are promoted in place
    Off,
    /// Default. Objects pointed to directly by old objects (targets of remembered slots) or from other heaps through [`crate::Far`] are promoted in place, the rest move:
    /// moved objects are referenced only by young objects and roots, which are all relocated (`Trace::relocate`), so not a byte of an old object changes
    #[default]
    SkipRemembered,
    /// Remembered slots are rewritten to the new address as well, so objects pointed to directly by old objects also move. Usable only when old objects store the address nowhere but in a `Slot`
    /// (for example, a copy of the address kept next to the `Slot` would not be updated)
    Full,
}

impl From<u8> for YoungEvacuation {
    fn from(v: u8) -> Self {
        match v {
            0 => Self::Off,
            2 => Self::Full,
            _ => Self::SkipRemembered,
        }
    }
}

/// The hook [`Heap::on_collect_needed`] installs.
type CollectHook<'heap> = Box<dyn Fn() + Send + Sync + 'heap>;

/// [`Heap::set_collect_threshold`] unset: the growth policy of [`Heap::collect_if_needed`] decides.
const AUTO_THRESHOLD: usize = usize::MAX;

/// Why a `try_` allocation ([`Scope::try_alloc_tail`] and the others) was refused. Nothing was taken, registered or counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AllocError {
    /// The object (header, value and tail) would be larger than [`MAX_OBJECT`] bytes; `bytes` is `usize::MAX` when the size does not even fit a word
    TooLarge { bytes: usize },
    /// The system had no memory for a large object of `bytes` bytes
    OutOfMemory { bytes: usize },
}

impl AllocError {
    /// The granule-aligned size of an object of `fixed` bytes (header and value) with a `tail`, or [`AllocError::TooLarge`].
    fn checked(fixed: usize, tail: usize) -> Result<usize, Self> {
        match fixed.checked_add(tail).and_then(|b| b.checked_next_multiple_of(GRANULE)) {
            Some(bytes) if bytes <= MAX_OBJECT => Ok(bytes),
            Some(bytes) => Err(Self::TooLarge { bytes }),
            None => Err(Self::TooLarge { bytes: usize::MAX }),
        }
    }
}

impl core::fmt::Display for AllocError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::TooLarge { bytes } => write!(f, "object too large: {bytes} bytes (at most {MAX_OBJECT} per object)"),
            Self::OutOfMemory { bytes } => write!(f, "out of memory for a large object of {bytes} bytes"),
        }
    }
}

impl core::error::Error for AllocError {}

/// Heap statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Live bytes after the last collection (including headers)
    pub live: usize,
    /// Bytes newly taken since the last collection
    pub allocated: usize,
    pub blocks: usize,
    pub large: usize,
    /// Bytes charged with [`Scope::charge_external`] now
    pub external: usize,
    /// Storage units in use now ([`Heap::su_current`])
    pub su: SuUsage,
    pub collections: u64,
    /// How many of them were young collections
    pub young_collections: u64,
    /// Blocks evacuated and bytes moved by the last collection
    pub evacuated_blocks: usize,
    pub evacuated_bytes: usize,
}

/// The kind of a collection ([`Heap::last_collection`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CollectionKind {
    Young,
    /// Full (stop-the-world, or the end of concurrent marking)
    Full,
    /// [`Heap::collect_group`]
    Group,
}

impl Heap<'_> {
    /// A new heap that collects with at most `threads` threads, with a brand of its own: everything made in it carries `'heap`, so nothing of it can be used
    /// with any other heap (checked at compile time). The heap is the outermost scope and lives for the closure.
    #[expect(clippy::new_ret_no_self, reason = "the heap lives in the closure, so its brand cannot escape")]
    pub fn new<R>(threads: NonZeroUsize, f: impl for<'heap> FnOnce(Heap<'heap>) -> R) -> R {
        f(Heap::build(threads))
    }
}

impl Heap<'_> {
    /// A new heap with a brand the caller picks, for heaps that must be stored in structs or collections.
    ///
    /// # Safety
    /// No two heaps alive at the same time may share a brand while objects of one could be handed to the other: the brand is what keeps a
    /// [`ScopeLocal`] of one heap out of the other's objects.
    pub unsafe fn new_unchecked(threads: NonZeroUsize) -> Self {
        Self::build(threads)
    }
}

impl<'heap> Heap<'heap> {
    fn build(threads: NonZeroUsize) -> Self {
        Self {
            _brand: PhantomData,
            pool: Pool::new(threads),
            door: Bell::default(),
            panics: Panics::default(),
            broken: AtomicBool::new(false),
            epoch: 1,
            marking: AtomicU32::new(0),
            gate: CachePadded::new(AtomicU64::new(0)),
            grey: Injector::new(),
            remembered: Injector::new(),
            rc_log: Injector::new(),
            decs: Injector::new(),
            dirty: Injector::new(),
            rc_valid: AtomicBool::new(false),
            rc_parity: AtomicBool::new(false),
            black: Injector::new(),
            rc_roots: Vec::new(),
            young_since_full: 0,
            last: None,
            young_collections: 0,
            collections: 0,
            blocks: SegVec::default(),
            available: Injector::new(),
            large: SegVec::default(),
            sweeper: Sweeper::default(),
            parallel_drop: AtomicBool::new(true),
            young_evacuation: AtomicU8::new(YoungEvacuation::default() as u8),
            shrinking: AtomicBool::new(false),
            pages: Pages::default(),
            roots: Arc::default(),
            weaks: Arc::default(),
            handles: RootTable::default(),
            allocated: AtomicUsize::new(0),
            external_allocated: AtomicUsize::new(0),
            units: StorageUnits::default(),
            external_live: AtomicUsize::new(0),
            threshold: AtomicUsize::new(AUTO_THRESHOLD),
            collect_armed: AtomicBool::new(true),
            on_collect: None,
            recent: [0; WARM_CYCLES],
            young_allocated: 0,
            automatic: false,
            evacuated: (0, 0),
            spare: AtomicPtr::new(null_mut()),
        }
    }

    /// Open a scope holding the heap exclusively: allocate, derive smaller scopes, and collect inside it ([`Scope::collect`]).
    /// Objects allocated in it survive the scope only if they hang from a [`ScopeGlobal`] (directly or indirectly).
    pub fn scope<R>(&mut self, f: impl for<'life> FnOnce(&mut Scope<'heap, 'life>) -> R) -> R {
        self.check_whole();
        let mut tlab = self.take_tlab();
        tlab.adopt((self.id(), self.collections));
        let marking = NonZeroU32::new(*self.marking.get_mut());
        let r = {
            // Even if the closure panics, the gathered start bits must be written: if they were missed, the next pause recomputing lines would take lines of live objects as free
            let heap = NonNull::from(&mut *self);
            // SAFETY: a field of the heap just borrowed
            let flush = Flush(&tlab, unsafe { NonNull::new_unchecked(&raw mut (*heap.as_ptr()).units) });
            let mut s = Scope { heap, tlab: NonNull::from(flush.0), exclusive: true, marking: Cell::new(marking), _brand: PhantomData };
            f(&mut s)
        };
        self.put_tlab(tlab);
        r
    }

    /// Open a scope that may run on several threads at once (each with its own scope). It cannot collect; collections wait until every shared scope has ended.
    pub fn scope_shared<R>(&self, f: impl for<'life> FnOnce(&mut Scope<'heap, 'life>) -> R) -> R {
        let mut tlab = self.take_tlab();
        let r = self.scope_shared_in(&mut tlab, f);
        self.put_tlab(tlab);
        r
    }

    /// As [`Heap::scope_shared`], but with the caller's own allocation buffer (a thread that opens scopes repeatedly keeps it, saving a new block every time).
    pub fn scope_shared_in<R>(&self, tlab: &mut Tlab, f: impl for<'life> FnOnce(&mut Scope<'heap, 'life>) -> R) -> R {
        self.check_whole();
        let _inside = Inside::enter(self);
        tlab.adopt((self.id(), self.collections));
        // Concurrent marking starts only with no scopes open and ends only with the heap held exclusively, so it does not change within a shared scope
        let marking = NonZeroU32::new(self.marking.load(Ordering::Acquire));
        let flush = Flush(tlab, NonNull::from(&self.units));
        let mut s = Scope { heap: NonNull::from(self), tlab: NonNull::from(flush.0), exclusive: false, marking: Cell::new(marking), _brand: PhantomData };
        f(&mut s)
    }

    #[expect(clippy::unnecessary_box_returns, reason = "`spare` keeps it as a raw pointer")]
    fn take_tlab(&self) -> Box<Tlab> {
        let spare = self.spare.swap(null_mut(), Ordering::AcqRel);
        if spare.is_null() {
            Box::default()
        } else {
            // SAFETY: spare only ever holds Tlabs from Box::into_raw, and after the swap it is ours alone
            unsafe { Box::from_raw(spare) }
        }
    }

    fn put_tlab(&self, tlab: Box<Tlab>) {
        let tlab = Box::into_raw(tlab);
        if self.spare.compare_exchange(null_mut(), tlab, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            // SAFETY: it was not put back, so it is still ours alone
            drop(unsafe { Box::from_raw(tlab) });
        }
    }

    /// Blocks and large objects, swept or not: what the number of collector threads goes by ([`Pool::sized`]).
    fn extent(&self) -> usize {
        self.blocks.len() + self.large.len() + self.sweeper.unfinished()
    }

    /// Concurrent marking: a short handshake at the start (wait until no thread is inside a scope, snapshot the roots); afterwards other threads scope as usual
    /// while this thread, using the collector pool, marks everything reachable from the roots (what the write barrier gathers meanwhile is left to the next [`Heap::collect`]).
    /// Does nothing and returns false when a round is already marking.
    ///
    /// Do not call it inside one of this heap's scopes (it would wait forever for itself to leave).
    pub fn mark_concurrently(&self) -> bool {
        self.check_whole();
        // The previous round judges death as "epoch ≠ this round", so it must be fully swept before the new round marks live objects with a newer epoch
        self.sweep_concurrently();
        let epoch = self.next_epoch();
        // The request bit doubles as a lock: whoever sets it first starts; if marking is already running, withdraw the request and return
        if self.gate.fetch_or(REQUEST, Ordering::AcqRel) & REQUEST != 0 {
            return false;
        }
        if self.marking.load(Ordering::Acquire) != 0 {
            self.gate.fetch_and(!REQUEST, Ordering::AcqRel);
            self.door.ring();
            return false;
        }
        self.door.wait(|| self.gate.load(Ordering::Acquire) & !REQUEST == 0);
        // The epoch must be published only after scope is empty: otherwise a mutator that entered first and sees "marking" allocates black,
        // while an earlier mutator without the write barrier could still hang things under that black object, which is not traced again after the snapshot ⇒ missed marks
        self.marking.store(epoch, Ordering::Release);
        // Reference counts are recounted along the way: flip the parity (old counts are void) and increment every edge while scanning. Counts are untrustworthy, and nothing is released by count,
        // until the end fills in the rest (edges of black objects, slots rewritten during marking)
        let parity = !self.rc_parity.fetch_xor(true, Ordering::AcqRel);
        self.rc_valid.store(false, Ordering::Release);
        // Logs from before the handshake recorded "last counted" under the old parity: if the object is alive it gets scanned and switched to counting the current value; if it died, settling it at the end
        // would subtract the old value from counts made by other edges in the new round ⇒ drop them (logged flags left on slots are cleared when scanning recounts them)
        drop(Self::drain(&self.rc_log));
        // SAFETY: the request is set and nobody is inside a scope ⇒ no mutators (dropping root handles is unaffected)
        let roots = unsafe { self.roots.settle() };
        Marking::seed(&self.pages.types, &self.grey, &roots, epoch);
        // Handles are copied around as plain values with no barrier, so the snapshot cannot tell which entries lose their last holder meanwhile: every entry is a root this round
        // SAFETY: as above
        Marking::seed(&self.pages.types, &self.grey, &unsafe { self.handles.settle() }, epoch);
        self.gate.fetch_and(!REQUEST, Ordering::AcqRel);
        self.door.ring();
        // The snapshot is all there is to mark: what is allocated from now on is black
        let broken = Broken(&self.broken);
        let team = self.pool.team(self.extent());
        Marking::new(team.len(), &self.pages.types, epoch, &self.grey).counting(Some(parity)).logging(&self.rc_log).run(&team);
        core::mem::forget(broken);
        true
    }

    /// Slots rewritten during concurrent marking: new value +1, last counted value −1 (the scan may have counted before or after the write; settling is right either way).
    /// Decrements apply only to objects alive this round (dead ones are about to be swept and must not be touched) and go on the queue for the background. SAFETY: see the caller (heap held exclusively).
    fn settle_concurrent_log(&mut self, epoch: u32) {
        let parity = *self.rc_parity.get_mut();
        for addr in Self::drain(&self.rc_log) {
            // SAFETY: the logged slot's object was reachable when written; the heap is held exclusively and sweeping has not started, so the memory is there
            let slot = unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(addr) };
            let (cur, prev) = slot.recount();
            if let Some(cur) = cur {
                // SAFETY: the object the slot points at now is still there (sweeping has not started)
                unsafe { &*cur }.rc_inc(parity);
            }
            // SAFETY: as above
            if let Some(prev) = prev
                && unsafe { &*prev }.is_marked(epoch)
            {
                self.decs.push(prev.expose_provenance());
            }
        }
    }

    /// To be asked before anything that relies on what is marked.
    fn check_whole(&self) {
        assert!(!self.broken.load(Ordering::Acquire), "a `Trace` panicked while this heap was marked: all that can be done with it is to drop it");
    }

    /// Does `work`, then `after` whether `work` panicked or not.
    fn and_then<R>(&mut self, work: impl FnOnce(&mut Self) -> R, after: impl FnOnce(&mut Self)) -> R {
        let done = catch_unwind(AssertUnwindSafe(|| work(self)));
        after(self);
        done.unwrap_or_else(|e| resume_unwind(e))
    }

    /// The next round's epoch.
    fn next_epoch(&self) -> u32 {
        self.epoch.checked_add(1).filter(|&e| e <= MAX_EPOCH).expect("out of epochs")
    }

    /// Pick evacuation candidates among the available blocks unused since sweeping: sparse blocks with less than [`EVACUATE_LIVE`] live bytes (and not empty), at most
    /// [`EVACUATE_MAX`]; evacuate only with at least [`EVACUATE_MIN`]. The other blocks go to `targets` as destinations. Returns the number of blocks to evacuate (0 = none).
    fn pick_evacuation(available: &[Block], targets: &Injector<Block>) -> usize {
        let live = |b: &Block| b.live_since_sweep().filter(|&live| live > 0 && live < EVACUATE_LIVE);
        let mut sparse: Vec<(usize, Block)> = available.iter().filter_map(|b| live(b).map(|l| (l, *b))).collect();
        // Move the sparsest first (least to move, most freed); not enough candidates means no evacuation
        sparse.sort_unstable_by_key(|&(l, _)| l);
        sparse.truncate(EVACUATE_MAX);
        if sparse.len() < EVACUATE_MIN {
            sparse.clear();
        }
        for &(_, b) in &sparse {
            b.set_evacuate();
        }
        for &b in available {
            if !b.is_evacuating() {
                targets.push(b);
            }
        }
        sparse.len()
    }

    /// Write barrier: an old value overwritten during concurrent marking is marked (with the lines it spans) and put on the grey queue if not yet marked (preserving the snapshot).
    /// Objects on the grey queue are already marked and are only traced when taken out, so marking must happen here first.
    fn remember(&self, old: *const Header, epoch: u32) {
        // SAFETY: old comes from a slot of this heap (alive at the snapshot) or from the weak table (alive since the last pause, count stuck), so it is not collected this round
        let h = unsafe { &*old };
        if h.mark(epoch) {
            if !h.is_large() {
                Block::containing(old.cast()).mark_lines(old.cast(), h.bytes(), epoch);
            }
            self.grey.push(old.expose_provenance());
        }
    }

    /// Take a block for an allocation buffer: a swept one first; otherwise take an unswept one and sweep it on the spot (lazy sweeping), using it if possible; finally open a new one.
    fn acquire(&self) -> Block {
        self.allocated.fetch_add(BLOCK, Ordering::Relaxed);
        self.check_collect();
        loop {
            match self.available.steal() {
                Steal::Success(b) => {
                    b.unlist();
                    b.reused();
                    return b;
                }
                Steal::Retry => continue,
                Steal::Empty => {}
            }
            match self.sweeper.sweep_next_block(self) {
                Some(Outcome::Usable(b)) => {
                    b.reused();
                    self.blocks.push(b);
                    self.sweeper.finished();
                    return b;
                }
                Some(other) => {
                    self.block(other);
                    self.sweeper.finished();
                }
                None => break,
            }
        }
        self.fresh()
    }

    /// Take a block for overflow allocation: look among available blocks for one with a hole fitting `bytes` (at most [`OVERFLOW_TRIES`]; those that do not fit go back on the available queue for small objects),
    /// otherwise open a new block.
    fn acquire_for(&self, bytes: usize) -> Block {
        self.allocated.fetch_add(BLOCK, Ordering::Relaxed);
        self.check_collect();
        let mut rejected = Vec::new();
        let mut found = None;
        while rejected.len() < OVERFLOW_TRIES {
            match self.available.steal() {
                Steal::Success(b) if b.has_hole(bytes, self.epoch) => {
                    found = Some(b);
                    break;
                }
                Steal::Success(b) => rejected.push(b),
                Steal::Retry => {}
                Steal::Empty => break,
            }
        }
        for b in rejected {
            self.available.push(b);
        }
        match found {
            Some(b) => {
                b.unlist();
                b.reused();
                b
            }
            None => self.fresh(),
        }
    }

    fn fresh(&self) -> Block {
        let b = Block::new(&self.pages);
        self.blocks.push(b);
        b
    }

    /// How young collections move surviving young objects (default [`YoungEvacuation::SkipRemembered`]). Moved objects change address:
    /// structures indexed by address must update in `Trace::relocate`, and as long as they point at young objects they must themselves be young
    /// (young collections do not scan old objects; for example, move into a newly allocated object when changing).
    pub fn set_young_evacuation(&self, mode: YoungEvacuation) {
        self.young_evacuation.store(mode as u8, Ordering::Relaxed);
    }

    /// The previous round's sweep is not finished yet (mutators sweep along when they need blocks, or call [`Heap::sweep_concurrently`]).
    /// Where dead objects are finalized: true (default) = in parallel on all collector threads; false = only on the thread calling [`Heap::collect`] / [`Heap::collect_young`] /
    /// [`Heap::sweep_concurrently`] (marking, judging death, clearing start bits and computing lines stay parallel; blocks a mutator sweeps along are still finalized on its own thread).
    ///
    /// Turn it off when destructors free memory allocated on mutator threads (`Box`, `String`…): freeing across threads makes the allocator contend (glibc's arena locks),
    /// often slower than finalizing on one thread.
    pub fn set_parallel_drop(&self, on: bool) {
        self.parallel_drop.store(on, Ordering::Relaxed);
    }

    /// Bytes the heap holds now: its blocks (32 KiB each), its large objects and the bytes charged
    /// outside it ([`Heap::charge_external`], [`Heap::charge_held`]). It goes down only when sweeping gives blocks back or frees large objects, or a charge is dropped, so it does not depend on which collection ran last.
    pub fn used(&self) -> usize {
        self.units.footprint().total(self.pages.held())
    }

    /// The storage units (128 KiB each) the heap takes now, worked out at each call: in all ([`Heap::used`]), and what its objects take of that. What scopes open on
    /// other threads allocated since they last took a block is not in the latter yet.
    pub fn su_current(&self) -> SuUsage {
        self.units.footprint().usage(self.pages.held())
    }

    /// Bytes the heap's objects take now, headers and the bytes charged outside it included, without the free space in blocks that [`Heap::used`] counts. An object counts until
    /// it is swept or released.
    pub fn effective(&self) -> usize {
        self.units.footprint().effective()
    }

    /// Call `hook` whenever `trigger` happens at one of `levels` (in units). `watch` is a number of the caller's choice that names it; a hook set under it before is
    /// replaced. Any number of hooks can be set.
    ///
    /// Each level waits for its own change and goes on doing so until [`Heap::set_su_level`] turns it off; the event says which one it was. When usage passes several
    /// at once, the hook is called for each, in the order they were given.
    ///
    /// Usage is looked at when a block is taken for allocation, a large object made, bytes charged, and a sweep finished ([`Heap::sweep_concurrently`], which every
    /// collection but [`Heap::finish_marking`] and [`Heap::finish_young`] ends with), so allocation inside a block costs nothing more, and bytes given back by
    /// dropping an [`ExternalCharge`] are seen at the next of these. The hook runs there, on that thread, so it must not use the heap: set a flag for the runtime to act on.
    pub fn watch_su(&mut self, watch: u32, trigger: SuTrigger, levels: &[NonZeroUsize], hook: impl Fn(&SuEvent) + Send + Sync + 'heap) {
        self.units.watch(watch, trigger, levels, hook, self.pages.held());
    }

    /// Move one level of the hook set under `watch` (`level` counts from 0 in the order they were given), which then waits for its change anew, or turn it off with
    /// `None`. The other levels are left alone. False when there is no such hook or level.
    pub fn set_su_level(&self, watch: u32, level: usize, su: Option<NonZeroUsize>) -> bool {
        self.units.set_level(watch, level, su, self.pages.held())
    }

    /// Take the hook set under `watch` away, with all its levels, and drop it. False when there is no such hook. To revoke one level, or while scopes are open, use
    /// [`Heap::set_su_level`] with `None`.
    pub fn unwatch_su(&mut self, watch: u32) -> bool {
        self.units.unwatch(watch)
    }

    fn observe_su(&self) {
        self.units.observe(self.pages.held());
    }

    /// Bytes charged with [`Scope::charge_external`] and not yet given back.
    pub fn external(&self) -> usize {
        self.units.footprint().external()
    }

    /// Charge `bytes` that an object of this heap owns outside it (a buffer's bytes): they count like a large object made now — in [`Heap::used`], against the
    /// limit and towards the next collection — until the returned charge is dropped. Dropping it (on any thread, also after the heap is gone) gives them back;
    /// keep it with the memory, so that finalizing the object gives the bytes back with it.
    pub fn charge_external(&self, bytes: usize) -> ExternalCharge {
        self.charged(self.units.footprint().charge_external(bytes))
    }

    /// As [`Heap::charge_external`], for bytes that are not the program's own buffers (code, source text, tables): all the same but that [`Heap::external`] leaves them out,
    /// so a host that gives buffers a budget of their own does not find these in it.
    pub fn charge_held(&self, bytes: usize) -> ExternalCharge {
        self.charged(self.units.footprint().charge_held(bytes))
    }

    /// `charge` was made: it brings the next collection closer, and the hooks look.
    fn charged(&self, charge: ExternalCharge) -> ExternalCharge {
        self.external_allocated.fetch_add(charge.bytes(), Ordering::Relaxed);
        self.check_collect();
        self.observe_su();
        charge
    }

    /// Whether `charge` counts against this heap.
    pub fn is_charged(&self, charge: &ExternalCharge) -> bool {
        self.units.footprint().is_charged(charge)
    }

    /// Set the collection threshold: once `bytes` were newly taken since the last collection (blocks taken for allocation, large objects made and bytes charged outside
    /// the heap), a collection is due — [`Heap::collect_if_needed`] collects, and the hook set with [`Heap::on_collect_needed`] is called. `None` returns
    /// to the growth policy (live bytes after the last collection plus the external bytes that survived it, times [`GROWTH`], at least [`MIN_TRIGGER`]).
    pub fn set_collect_threshold(&self, bytes: Option<NonZeroUsize>) {
        self.threshold.store(bytes.map_or(AUTO_THRESHOLD, NonZeroUsize::get), Ordering::Relaxed);
    }

    /// The bytes newly taken since the last collection at which a collection is due: the threshold set with [`Heap::set_collect_threshold`], or the growth policy.
    pub fn collect_threshold(&self) -> usize {
        match self.threshold.load(Ordering::Relaxed) {
            AUTO_THRESHOLD => (self.sweeper.live() + self.external_live.load(Ordering::Relaxed)).max(MIN_TRIGGER) * GROWTH,
            bytes => bytes,
        }
    }

    /// The hook called when a collection becomes due: the first block taken for allocation or large object made past the threshold calls it once, on the allocating thread,
    /// and so does [`Heap::request_collect`]. It is not called again until a collection runs; every collection arms it again. It runs inside an allocation, so it must not use
    /// the heap: set a flag for the runtime to collect at its next safe point. The compiler does not let the heap into a hook of its own:
    ///
    /// ```compile_fail
    /// paragc::Heap::new(std::num::NonZeroUsize::MIN, |mut heap| {
    ///     heap.on_collect_needed(|| heap.collect());
    /// });
    /// ```
    pub fn on_collect_needed(&mut self, hook: impl Fn() + Send + Sync + 'heap) {
        self.on_collect = Some(Box::new(hook));
    }

    /// Ask for a collection now, from any thread: calls the hook of [`Heap::on_collect_needed`] unless it was already called since the last collection. Returns whether it called it.
    pub fn request_collect(&self) -> bool {
        match &self.on_collect {
            Some(hook) if self.collect_armed.swap(false, Ordering::AcqRel) => {
                hook();
                true
            }
            _ => false,
        }
    }

    /// What the collection threshold is compared with: bytes taken in blocks and large objects plus bytes charged outside the heap since the last collection.
    /// It bounds what became garbage among the newly made objects, so a runtime that finds [`Heap::used`] over its limit can tell whether a collection may
    /// bring it back under.
    pub fn taken_since_collection(&self) -> usize {
        self.allocated.load(Ordering::Relaxed) + self.external_allocated.load(Ordering::Relaxed)
    }

    fn check_collect(&self) {
        if self.on_collect.is_some() && self.collect_armed.load(Ordering::Relaxed) && self.taken_since_collection() >= self.collect_threshold() {
            self.request_collect();
        }
    }

    pub fn is_sweeping(&self) -> bool {
        !self.sweeper.is_done()
    }

    /// Concurrent sweeping: on the collector pool, first finish the reference count decrements (cascading releases), then sweep the previous round's remaining blocks and large objects
    /// (mutators may run meanwhile and also sweep along); on return all of the previous round's dead objects are finalized.
    ///
    /// # Panics
    ///
    /// With what an object's destructor panicked with, here or in a mutator that swept along: once everything is swept, and the first one only.
    pub fn sweep_concurrently(&self) {
        let swept = !self.decs.is_empty() || !self.sweeper.is_done();
        let parallel_drop = self.parallel_drop.load(Ordering::Relaxed);
        if !self.decs.is_empty() {
            Releaser::new(&self.decs, &self.dirty, self.units.footprint(), &self.pages.types, &self.panics, self.epoch, self.rc_parity.load(Ordering::Acquire), parallel_drop).run(&self.pool, self.extent());
        }
        self.sweeper.finish(&self.pool, self, parallel_drop);
        // Dead objects of the last round are finalized, and with them their charges dropped: what is charged now survived it
        if swept {
            self.external_live.store(self.units.footprint().outside(), Ordering::Relaxed);
        }
        self.observe_su();
        self.panics.raise();
    }

    /// The large object at `p` is written: hand it to sweeping and count it. Not before: sweeping frees a large object with the size its header holds,
    /// so it must never see one whose header was not written.
    fn publish_large(&self, p: NonNull<Header>, bytes: usize) {
        self.large.push(Large(p));
        self.allocated.fetch_add(bytes, Ordering::Relaxed);
        self.units.footprint().large_made(bytes);
        self.check_collect();
        self.observe_su();
    }

    /// The kind of the last collection; None before the first.
    pub fn last_collection(&self) -> Option<CollectionKind> {
        self.last
    }

    pub fn stats(&self) -> Stats {
        Stats {
            live: self.sweeper.live(),
            allocated: self.allocated.load(Ordering::Relaxed),
            blocks: self.blocks.len(),
            large: self.large.len(),
            external: self.external(),
            su: self.su_current(),
            collections: self.collections,
            young_collections: self.young_collections,
            evacuated_blocks: self.evacuated.0,
            evacuated_bytes: self.evacuated.1,
        }
    }

    /// Collect once enough was newly taken since the last collection: usually a young collection (dead old objects are reclaimed by reference counting); tracing full collections run rarely, only for cycles
    /// and stuck counts — one per [`YOUNG_PER_FULL_RC`] young collections while counts are trustworthy; while they are not (after concurrent marking)
    /// one per [`YOUNG_PER_FULL`], to recount soon. Returns true if it collected.
    pub fn collect_if_needed(&mut self) -> bool {
        let live = self.sweeper.live().max(MIN_TRIGGER);
        let due = self.taken_since_collection() >= self.collect_threshold();
        if due {
            let every = if *self.rc_valid.get_mut() { YOUNG_PER_FULL_RC } else { YOUNG_PER_FULL };
            // Fragmented: blocks take FRAG_RATIO times more than "live + what this round may allocate" ⇒ a full collection (with evacuation) without waiting for its turn
            let fragmented = self.blocks.len() * BLOCK * FRAG_DEN > live * (1 + GROWTH) * FRAG_NUM;
            let young = self.young_since_full < every && !fragmented;
            self.automatic = true;
            self.and_then(if young { Self::collect_young } else { Self::collect }, |heap| heap.automatic = false);
        }
        due
    }

    /// Young collection: traces only objects allocated since the last collection (mark epoch not the last completed one), starting from the roots and remembered slots; it stops at old objects.
    /// Young objects reached are marked with the last completed epoch (promoted to old), then only blocks taken for allocation since the last collection are swept: unreached young objects are finalized
    /// and their lines freed. Old objects are not touched (dead old objects wait for the next full collection). On return all dead young objects are finalized.
    ///
    /// When concurrent marking is in progress, finishes it instead (a full collection).
    pub fn collect_young(&mut self) {
        self.finish_young();
        self.sweep_concurrently();
    }

    /// The pause of a young collection: mark and settle reference count increments; decrements and sweeping are left to a later [`Heap::sweep_concurrently`]
    /// (concurrent with mutators; mutators also sweep along when they need blocks).
    pub fn finish_young(&mut self) {
        if *self.marking.get_mut() != 0 {
            self.finish_marking();
            return;
        }
        self.begin_young();
        let epoch = self.epoch;
        let mode = self.young_mode();
        let remembered = self.take_remembered();
        let counting = *self.rc_valid.get_mut();
        let parity = *self.rc_parity.get_mut();
        let team = self.pool.team(self.blocks.len() + self.large.len());
        // While a promoted object is scanned, each of its edges is incremented (young objects' edges are counted from promotion on)
        let mark = Marking::new(team.len(), &self.pages.types, epoch, &self.grey).counting(counting.then_some(parity)).ephemerons(true).young();
        let moved = AtomicUsize::new(0);
        if mode == YoungEvacuation::Off {
            // SAFETY: &mut self ⇒ no mutators
            Marking::seed(&self.pages.types, &self.grey, &unsafe { self.roots.settle() }, epoch);
            // Old objects store handles with no barrier, so no remembered slot records an old object holding a young object's handle: every entry is a root of a young collection
            // SAFETY: as above
            Marking::seed(&self.pages.types, &self.grey, &unsafe { self.handles.settle() }, epoch);
            Marking::seed_slots(&self.pages.types, &self.grey, &remembered, epoch);
            mark.run(&team);
        } else {
            // Every block taken for allocation since the last collection is evacuated (old objects in it do not move: they were marked long ago this round); objects move into available and new blocks
            let young: Vec<Block> = self.blocks.take();
            for &b in &young {
                if b.live_since_sweep().is_none() {
                    b.set_evacuate();
                }
            }
            self.blocks.extend(young);
            // Young objects pointed to directly from other heaps are marked in place first (not moved)
            let mut pinned = Vec::new();
            // SAFETY: no mutators
            unsafe { self.roots.pinned(|h| pinned.push(h)) };
            Marking::seed(&self.pages.types, &self.grey, &pinned, epoch);
            let slots: &[usize] = if mode == YoungEvacuation::Full {
                &remembered
            } else {
                // Objects pointed to directly by old objects are marked in place too
                Marking::seed_slots(&self.pages.types, &self.grey, &remembered, epoch);
                &[]
            };
            let mark = mark.evacuating(&self.roots, &self.available, &self.blocks, &self.pages, &moved, epoch).relocating_slots(slots).relocating_handles(&self.handles);
            mark.run(&team);
        }
        drop(team);
        // Reference counts (when trustworthy) are settled after marking (objects may have moved, so the new addresses are used): current roots +1, logged slots settle "new value +1,
        // last counted value −1", and the previous round's roots are decremented now (deferred)
        // SAFETY: &mut self ⇒ no mutators
        let roots = unsafe { self.roots.settle() };
        let mut decs = Vec::new();
        if counting {
            for &root in &roots {
                // SAFETY: roots point at live objects
                unsafe { &*root }.rc_inc(parity);
            }
            decs.append(&mut self.rc_roots);
        } else {
            self.rc_roots.clear();
        }
        for addr in Self::drain(&self.rc_log) {
            // SAFETY: the logged slot's object was reachable when written and is not freed before this collection
            let slot = unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(addr) };
            if counting {
                let (cur, prev) = slot.recount();
                if let Some(cur) = cur {
                    // SAFETY: the slot currently points at a live object
                    unsafe { &*cur }.rc_inc(parity);
                }
                decs.extend(prev.map(<*const Header>::expose_provenance));
            } else {
                slot.unlog();
            }
        }
        if counting {
            self.rc_roots = roots.iter().map(|r| r.expose_provenance()).collect();
            // All increments are done; decrements go to the background (sweep_concurrently)
            for addr in decs {
                self.decs.push(addr);
            }
        }
        // SAFETY: no mutators; marking (including young evacuation) is done and sweeping has not started
        unsafe { self.weaks.clear_unreached(epoch, parity) };
        // SAFETY: as above
        unsafe { self.handles.reap(epoch, parity) };
        // Sweep only blocks taken for allocation since the last collection (young objects can only be there); untouched old blocks go back as they are
        let (young, old): (Vec<Block>, Vec<Block>) = self.blocks.take().into_iter().partition(|b| b.live_since_sweep().is_none());
        self.blocks.extend(old);
        let large = self.large.take();
        let spare = (*self.allocated.get_mut() / BLOCK).max(MIN_SPARE_BLOCKS);
        self.warm_for_next_cycle(false);
        self.sweeper.start(epoch, young, large, spare, false);
        self.evacuated = (0, moved.into_inner());
        self.young_allocated = *self.allocated.get_mut();
        *self.allocated.get_mut() = 0;
        *self.external_allocated.get_mut() = 0;
        *self.collect_armed.get_mut() = true;
        self.young_collections += 1;
        self.finished(CollectionKind::Young);
        self.young_since_full += 1;
    }

    fn begin_young(&mut self) {
        self.check_whole();
        self.sweep_concurrently();
        self.recompute_dirty();
        *self.broken.get_mut() = true;
    }

    /// Blocks in which objects were released in the background: recompute lines from the old objects still there (young objects' lines are marked by the young trace, dead ones reclaimed by sweeping).
    /// Blocks taken for allocation may hold unswept dead young objects (start bits still set): only recompute lines without putting them back on the available queue, and let the young sweep classify them
    fn recompute_dirty(&mut self) {
        let epoch = self.epoch;
        let mut dirty = Self::drain(&self.dirty);
        dirty.sort_unstable_by_key(|b| b.line(0).addr());
        dirty.dedup();
        for b in dirty {
            // SAFETY: exclusive; the objects marked in the start bitmap are not finalized yet
            if unsafe { b.recompute_lines(epoch) } && b.list() {
                self.available.push(b);
            }
        }
    }

    /// How this young collection moves objects: as configured, except that when the last young collection kept nearly everything (young objects that tend to live a while, such as batches built and then
    /// dropped whole), they are promoted in place — moving them would only copy what was just allocated, and the blocks are not fragmented (survivors are packed); fragmentation is left to full-collection evacuation.
    /// Call after the previous round is swept (so the live byte count is complete).
    fn young_mode(&mut self) -> YoungEvacuation {
        let allocated = core::mem::take(&mut self.young_allocated);
        let mode = YoungEvacuation::from(*self.young_evacuation.get_mut());
        if allocated > 0 && self.sweeper.live() * YOUNG_COPY_DEN > allocated * YOUNG_COPY_NUM { YoungEvacuation::Off } else { mode }
    }

    /// Empty a queue.
    fn drain<T>(queue: &Injector<T>) -> Vec<T> {
        let mut out = Vec::new();
        loop {
            match queue.steal() {
                Steal::Success(v) => out.push(v),
                Steal::Retry => {}
                Steal::Empty => return out,
            }
        }
    }

    /// Full collection: [`Heap::finish_marking`], then finish sweeping right away (on return dead objects are finalized).
    pub fn collect(&mut self) {
        self.finish_marking();
        self.sweep_concurrently();
    }

    /// Set the cap of the [`Pages`] warm pool before sweeping. The spare empty blocks kept by sweeping follow this round's take; under a growing load (more live data, a higher trigger)
    /// the next round needs more, and the excess blocks given back and taken again cost `madvise` plus faulting in whole blocks. So spares plus the warm pool together keep as many as the most
    /// taken in any of the last [`WARM_CYCLES`] rounds; once the load drops the excess goes back to the system within a few rounds. Only automatic collections
    /// ([`Heap::collect_if_needed`]) keep these; direct collections ([`Heap::collect`] and others) and `shrinking` keep no warm pool.
    fn warm_for_next_cycle(&mut self, shrinking: bool) {
        self.recent.rotate_right(1);
        self.recent[0] = *self.allocated.get_mut() / BLOCK;
        let most = self.recent.iter().copied().max().unwrap_or(0);
        let cap = if shrinking || !self.automatic { 0 } else { most - self.recent[0] };
        self.pages.set_warm_cap(cap);
    }

    /// Give as much memory as possible back to the system (like cppgc's memory-reducing GC): a full collection (with evacuation) that keeps no empty blocks
    /// and `madvise`s whole pages of free lines in partially used blocks (allocating there later faults pages in again, so ordinary collections do not do it).
    /// Suited to idle times or when the process is under memory pressure.
    pub fn shrink(&mut self) {
        *self.shrinking.get_mut() = true;
        self.and_then(Self::collect, |heap| *heap.shrinking.get_mut() = false);
    }

    /// Collect, then list what is alive: every object, what it holds and what the roots are, to see where memory went and why it stays. Nothing else runs in the heap
    /// meanwhile, and a round of concurrent marking under way is finished first.
    pub fn snapshot(&mut self) -> Snapshot {
        // Garbage made during a concurrent round outlives it, and would count without being listed
        if *self.marking.get_mut() != 0 {
            self.finish_marking();
        }
        self.collect();
        // SAFETY: &mut self ⇒ no mutators
        let roots = unsafe { self.roots.settle() };
        // SAFETY: the roots of this heap, held exclusively, right after a collection
        unsafe { Snapshot::take(&self.pages.types, roots) }
    }

    /// Finish marking: if concurrent marking is in progress, drain the grey objects gathered by the write barrier to complete it; otherwise mark in parallel from every [`crate::ScopeGlobal`];
    /// then hand every block to the sweeper and return — sweeping then proceeds concurrently with mutators (mutators sweep along when they need blocks,
    /// or some thread calls [`Heap::sweep_concurrently`]). The pause is only the end of marking.
    pub fn finish_marking(&mut self) {
        self.check_whole();
        self.sweep_concurrently();
        // Reference counts are recounted along the way (old counts void; every edge scanned +1 and slots switch to counting the current value): stop-the-world flips the parity here;
        // concurrent marking flipped it at the handshake and its scan already counted part; below, black objects' edges are added and slots rewritten during marking are settled
        let concurrent = *self.marking.get_mut() != 0;
        self.begin_full(concurrent);
        let count = Some(*self.rc_parity.get_mut());
        // SAFETY: &mut self ⇒ no mutators
        let roots = unsafe { self.roots.settle() };
        let marking = *self.marking.get_mut();
        let epoch = if marking == 0 { self.next_epoch() } else { marking };
        let team = self.pool.team(self.blocks.len() + self.large.len());
        // Swept available blocks unused since: without concurrent marking, the sparse ones are picked for evacuation and the rest become destinations
        let available = self.take_available();
        let targets = Injector::new();
        let mut evacuate = if marking == 0 { Self::pick_evacuation(&available, &targets) } else { 0 };
        if evacuate > 0 {
            // Objects pointed to directly from other heaps must not move: their blocks are taken off evacuation and become destinations. This must happen before marking starts,
            // otherwise another worker might reach the object through an edge inside the heap first and move it
            let mut pin = |h: *const Header| {
                // SAFETY: entries point at live objects of this heap
                if !unsafe { &*h }.is_large() && Block::containing(h.cast()).pin() {
                    evacuate -= 1;
                    targets.push(Block::containing(h.cast()));
                }
            };
            // SAFETY: no mutators
            unsafe { self.roots.pinned(&mut pin) };
        }
        // Black objects from concurrent marking: marked but never scanned, so they go on the grey queue for the final marking to scan once (only for counting)
        for addr in Self::drain(&self.black) {
            self.grey.push(addr);
        }
        // Ephemeron keys are weak only stop-the-world: concurrent marking (and the end of it) keeps them strongly
        let mark = Marking::new(team.len(), &self.pages.types, epoch, &self.grey).counting(count).ephemerons(!concurrent);
        let moved = AtomicUsize::new(0);
        if evacuate > 0 {
            mark.evacuating(&self.roots, &targets, &self.blocks, &self.pages, &moved, self.epoch).run(&team);
        } else {
            if marking == 0 {
                Marking::seed(&self.pages.types, &self.grey, &roots, epoch);
            }
            mark.run(&team);
        }
        drop(team);
        if concurrent {
            self.settle_concurrent_log(epoch);
        }
        // SAFETY: no mutators; marking (including evacuation) is done and sweeping has not started
        unsafe { self.weaks.clear_unreached(epoch, *self.rc_parity.get_mut()) };
        // SAFETY: as above
        unsafe { self.handles.reap(epoch, *self.rc_parity.get_mut()) };
        self.end_full(epoch, (evacuate, moved.into_inner()));
    }

    /// Bookkeeping at the start of a full collection (exclusive): full marking re-marks lines and finds every live object, so dirty blocks and the remembered set are no longer needed;
    /// a stop-the-world one flips the count parity here (slots logged before marking: if their object is alive it is scanned and switched to the current value; if dead, nothing to do).
    fn begin_full(&mut self, concurrent: bool) {
        *self.broken.get_mut() = true;
        drop(Self::drain(&self.dirty));
        let remembered = self.take_remembered();
        drop(remembered);
        self.young_since_full = 0;
        if !concurrent {
            drop(Self::drain(&self.rc_log));
            let parity = self.rc_parity.get_mut();
            *parity = !*parity;
        }
        self.rc_roots.clear();
    }

    /// Take the remembered set; its slots are recorded again when written after this.
    fn take_remembered(&mut self) -> Vec<usize> {
        let remembered = Self::drain(&self.remembered);
        for &addr in &remembered {
            // SAFETY: the slot lives in the object written to; that object was reachable when written and is not freed before this collection (see Scope::written)
            unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(addr) }.forget();
        }
        remembered
    }

    /// Take every available block out (after a full collection the sweeper reclassifies them and puts them back).
    fn take_available(&self) -> Vec<Block> {
        let available = Self::drain(&self.available);
        for b in &available {
            b.unlist();
        }
        available
    }

    /// End of a full collection (exclusive): counts are trustworthy; every block goes to the sweeper (blocks opened during evacuation are registered too), and the swept available blocks return
    /// to available one by one later (they are all in blocks anyway). `evacuated`: blocks and bytes evacuated.
    fn end_full(&mut self, epoch: u32, evacuated: (usize, usize)) {
        self.young_allocated = 0;
        *self.rc_valid.get_mut() = true;
        let blocks = self.blocks.take();
        let large = self.large.take();
        // Spare empty blocks: the next round probably takes about as many blocks as the last one did; the rest go back to the system.
        // Keeping too few means opening new blocks every round (zeroing + page faults), e.g. a load with many temporaries is nearly all empty every round
        let shrinking = *self.shrinking.get_mut();
        let spare = if shrinking { 0 } else { (*self.allocated.get_mut() / BLOCK).max(MIN_SPARE_BLOCKS) };
        self.warm_for_next_cycle(shrinking);
        self.sweeper.start(epoch, blocks, large, spare, shrinking);
        self.evacuated = evacuated;
        self.epoch = epoch;
        *self.marking.get_mut() = 0;
        *self.allocated.get_mut() = 0;
        *self.external_allocated.get_mut() = 0;
        *self.collect_armed.get_mut() = true;
        self.finished(CollectionKind::Full);
    }

    /// Count a finished collection.
    fn finished(&mut self, kind: CollectionKind) {
        *self.broken.get_mut() = false;
        self.collections += 1;
        self.last = Some(kind);
    }

    /// Fully collect several heaps together, reclaiming cycles across heaps (A's object points to B through a [`crate::Far`] and B's points back; in single collections each other's entries are roots).
    ///
    /// Fars held by heaps of the group are not roots: each heap marks from its own [`crate::ScopeGlobal`]s (and Fars held from outside the group), and a traced Far hands its target to the target heap
    /// to continue marking until nothing new appears; an unmarked entry means the Far holding it is dead, so it is cleared. No evacuation. On return dead objects are finalized.
    /// Heaps with concurrent marking in progress finish it on their own first.
    pub fn collect_group(heaps: &mut [&mut dyn GroupMember]) {
        let mut heaps: Vec<&mut Heap<'static>> = heaps.iter_mut().map(|h| h.member()).collect();
        let heaps = &mut heaps[..];
        for h in heaps.iter() {
            h.check_whole();
        }
        for h in heaps.iter_mut() {
            if *h.marking.get_mut() != 0 {
                h.finish_marking();
            }
            h.sweep_concurrently();
        }
        let ids: Vec<usize> = heaps.iter().map(|h| h.id()).collect();
        let inside = |holder: usize| ids.contains(&holder);
        let mut epochs = Vec::with_capacity(heaps.len());
        for h in heaps.iter_mut() {
            h.begin_full(false);
            drop(h.take_available());
            let epoch = h.next_epoch();
            // SAFETY: &mut ⇒ no mutators
            let roots = unsafe { h.roots.settle_outside(inside) };
            Marking::seed(&h.pages.types, &h.grey, &roots, epoch);
            epochs.push(epoch);
        }
        let found = Injector::new();
        loop {
            for (h, &epoch) in heaps.iter().zip(&epochs) {
                if h.grey.is_empty() {
                    continue;
                }
                let team = h.pool.team(h.blocks.len() + h.large.len());
                Marking::new(team.len(), &h.pages.types, epoch, &h.grey).counting(Some(h.rc_parity.load(Ordering::Acquire))).grouping(&found).run(&team);
            }
            for (table, header) in Self::drain(&found) {
                // Heaps outside the group are not part of this collection; their entries are their own roots, nothing to do
                if let Some(j) = ids.iter().position(|&id| id == table) {
                    Marking::seed(&heaps[j].pages.types, &heaps[j].grey, &[core::ptr::with_exposed_provenance(header)], epochs[j]);
                }
            }
            if heaps.iter().all(|h| h.grey.is_empty()) {
                break;
            }
        }
        for (h, &epoch) in heaps.iter_mut().zip(&epochs) {
            // SAFETY: no mutators; sweeping has not started
            unsafe { h.roots.clear_dead(inside, epoch) };
            // SAFETY: as above
            unsafe { h.weaks.clear_unreached(epoch, *h.rc_parity.get_mut()) };
            // SAFETY: as above
            unsafe { h.handles.reap(epoch, *h.rc_parity.get_mut()) };
            h.end_full(epoch, (0, 0));
            h.last = Some(CollectionKind::Group);
        }
        for h in heaps.iter() {
            h.sweep_concurrently();
        }
    }
}

/// A heap of any brand, for [`Heap::collect_group`]. Implemented only by [`Heap`].
pub trait GroupMember: Sealed {
    #[doc(hidden)]
    fn member(&mut self) -> &mut Heap<'static>;
}

/// Keeps [`GroupMember`] implemented by this crate only: the trait lives in a private module and is not exported.
pub trait Sealed {}

impl Sealed for Heap<'_> {}

impl GroupMember for Heap<'_> {
    fn member(&mut self) -> &mut Heap<'static> {
        // SAFETY: the brand is a phantom lifetime; a group collection uses no branded handle, and the reference does not outlive the call
        unsafe { &mut *(&raw mut *self).cast::<Heap<'static>>() }
    }
}

/// Operations for this crate only: the trait lives in a private module and is not exported, so it is unreachable outside the crate.
pub trait HeapInternal {
    fn roots(&self) -> &Arc<RootTable>;

    fn weaks(&self) -> &Arc<RootTable>;

    fn handles(&self) -> &RootTable;

    /// The heap's identity: the address of its root table (the heap itself may move); never [`crate::handle::NO_HOLDER`].
    fn id(&self) -> usize;
}

impl HeapInternal for Heap<'_> {
    fn roots(&self) -> &Arc<RootTable> {
        &self.roots
    }

    fn weaks(&self) -> &Arc<RootTable> {
        &self.weaks
    }

    fn handles(&self) -> &RootTable {
        &self.handles
    }

    fn id(&self) -> usize {
        Arc::as_ptr(&self.roots).addr()
    }
}

/// The sweeper hands a swept item back to the heap: blocks go into the block table and usable ones onto available; live large objects return to the large object table.
impl Sink for Heap<'_> {
    fn block(&self, outcome: Outcome) {
        match outcome {
            Outcome::Usable(b) => {
                self.blocks.push(b);
                if b.list() {
                    self.available.push(b);
                }
            }
            Outcome::Full(b) => {
                self.blocks.push(b);
            }
            // SAFETY: an empty block (dead objects finalized) from this heap's pages, never used again
            Outcome::Release(b) => unsafe { b.release(&self.pages) },
        }
    }

    fn large(&self, survivor: Large) {
        self.large.push(survivor);
    }

    fn footprint(&self) -> &Footprint {
        self.units.footprint()
    }

    fn pages(&self) -> &Pages {
        &self.pages
    }

    fn panics(&self) -> &Panics {
        &self.panics
    }
}

impl Drop for Heap<'_> {
    fn drop(&mut self) {
        // No threads are started just to finalize
        let pool = core::mem::replace(&mut self.pool, Pool::new(NonZeroUsize::MIN)).settled();
        let parallel_drop = *self.parallel_drop.get_mut();
        // The blocks are unmapped as a whole right after, so returned ones need no madvise first
        self.pages.set_warm_cap(usize::MAX);
        // Finish the previous round, then sweep once without marking using an epoch newer than any (even objects under concurrent marking count as dead): everything is finalized and every empty block goes back, none kept as spare
        self.sweeper.finish(&pool, self, parallel_drop);
        // The next epoch is not enough: a collection that a `Trace` ended with a panic has marked with it
        let epoch = self.epoch.max(*self.marking.get_mut()).wrapping_add(2);
        let blocks = self.blocks.take();
        let large = self.large.take();
        while !matches!(self.available.steal(), Steal::Empty) {}
        self.sweeper.start(epoch, blocks, large, 0, false);
        self.sweeper.finish(&pool, self, parallel_drop);
        debug_assert!(self.blocks.is_empty() && self.large.is_empty());
        debug_assert_eq!(self.units.footprint().objects(), 0, "every object counted when made was counted off when it died");
        let spare = *self.spare.get_mut();
        if !spare.is_null() {
            // SAFETY: from Box::into_raw
            drop(unsafe { Box::from_raw(spare) });
        }
        // A second panic would end the process
        if !std::thread::panicking() {
            self.panics.raise();
        }
    }
}

/// When a scope ends (including by panic), write the start bits gathered by the allocation buffer into the blocks and count the bytes it cut.
///
/// The account is kept as a pointer: collecting inside a scope borrows the heap mutably, which a reference held across it would not survive.
struct Flush<'a, 'heap>(&'a Tlab, NonNull<StorageUnits<'heap>>);

impl Drop for Flush<'_, '_> {
    fn drop(&mut self) {
        self.0.flush_starts();
        // SAFETY: the scope this ends borrows the heap, and nothing holds it mutably once the scope's closure has returned
        unsafe { self.1.as_ref() }.footprint().small_made(self.0.cut());
    }
}

/// A thread's allocation buffer: a main cursor and an overflow cursor (each with its block, the line to search from, and the current hole's cursor and limit). Between two collections the blocks belong to it alone.
pub struct Tlab {
    /// (owning heap, collection count at the time); stale when it does not match
    owner: Cell<(usize, u64)>,
    main: Bump,
    /// Overflow allocation (medium objects: larger than a line and not fitting the main hole): a separate block / hole, leaving the main hole to small objects (Immix's overflow allocation)
    overflow: Bump,
    /// Start bits not yet written into the block: (a word of the start bitmap, bits to set). Consecutive objects mostly fall in the same word, so they are gathered and written at once when the word changes,
    /// instead of one atomic RMW per object. Between two collections the block belongs to this buffer only; start bits are read only during pauses (when every scope has ended and written them),
    /// and concurrent release by reference counting only clears other (old objects') bits, so writing late does no harm
    starts: Cell<(*const AtomicU64, u64)>,
}

impl Default for Tlab {
    fn default() -> Self {
        Self { owner: Cell::default(), main: Bump::default(), overflow: Bump::default(), starts: Cell::new((core::ptr::null(), 0)) }
    }
}

// SAFETY: the pointers refer to blocks it owns exclusively; after moving to another thread that thread owns them
unsafe impl Send for Tlab {}

impl Tlab {
    /// The heap changed or collected (`owner` = (heap, collection count)): the old blocks were swept and reclassified, so drop them.
    fn adopt(&mut self, owner: (usize, u64)) {
        self.flush_starts();
        if self.owner.get() != owner {
            *self = Self { owner: Cell::new(owner), ..Self::default() };
        }
    }

    /// Record that an object starts at `p` (see [`Tlab::starts`]).
    #[inline]
    fn note_start(&self, p: *const u8) {
        let (word, bit) = Block::containing(p).start_bit(p);
        let (cur, bits) = self.starts.get();
        if core::ptr::eq(cur, word) {
            self.starts.set((cur, bits | bit));
        } else {
            self.flush_starts();
            self.starts.set((word, bit));
        }
    }

    /// Write the gathered start bits into the block.
    fn flush_starts(&self) {
        let (word, bits) = self.starts.replace((core::ptr::null(), 0));
        if bits != 0 {
            // SAFETY: the word lies in a block owned by this buffer, which is not given back before a collection (and the bits were written when the scope before it ended)
            unsafe { &*word }.fetch_or(bits, Ordering::Relaxed);
        }
    }

    /// Bytes of the objects cut since the last call.
    fn cut(&self) -> usize {
        self.main.cut() + self.overflow.cut()
    }

    /// Bump-allocate `bytes` bytes (lines with marks older than `epoch` are free; take a block with `acquire` when no hole is left).
    /// Objects larger than a line that do not fit the main hole use the overflow cursor (its blocks come from `roomy(bytes)`: they must have a hole that fits), without discarding the rest of the main hole.
    fn bump(&self, bytes: usize, epoch: u32, acquire: impl Fn() -> Block, roomy: impl Fn(usize) -> Block) -> *mut u8 {
        if let Some(p) = self.main.fit(bytes) {
            return p;
        }
        if bytes > LINE {
            return self.overflow.take(bytes, epoch, &|| roomy(bytes));
        }
        self.main.take(bytes, epoch, &acquire)
    }
}

/// A bump-allocation cursor: the current block, the line to search for holes from next, and the current hole's cursor and limit.
struct Bump {
    block: Cell<Option<Block>>,
    line: Cell<usize>,
    cursor: Cell<*mut u8>,
    limit: Cell<*mut u8>,
    /// Where in the current hole the bytes not yet reported by [`Bump::cut`] begin, and those cut from earlier holes
    unreported: Cell<*mut u8>,
    earlier: Cell<usize>,
}

impl Default for Bump {
    fn default() -> Self {
        Self { block: Cell::default(), line: Cell::default(), cursor: Cell::new(null_mut()), limit: Cell::new(null_mut()), unreported: Cell::new(null_mut()), earlier: Cell::default() }
    }
}

impl Bump {
    /// Bytes cut since the last call.
    fn cut(&self) -> usize {
        let cursor = self.cursor.get();
        self.earlier.take() + (cursor.addr() - self.unreported.replace(cursor).addr())
    }

    /// Go on in the hole from `start` to `end`.
    fn enter(&self, start: *mut u8, end: *mut u8) {
        self.earlier.set(self.cut());
        self.cursor.set(start);
        self.unreported.set(start);
        self.limit.set(end);
    }

    /// Cut it from the current hole if it fits.
    fn fit(&self, bytes: usize) -> Option<*mut u8> {
        let cursor = self.cursor.get();
        (self.limit.get().addr() - cursor.addr() >= bytes).then(|| {
            self.cursor.set(cursor.wrapping_add(bytes));
            cursor
        })
    }

    /// If the current hole is too small, find the next hole in the current block (skipping those too small), or take a new block with `acquire` when none is left.
    fn take(&self, bytes: usize, epoch: u32, acquire: &impl Fn() -> Block) -> *mut u8 {
        loop {
            if let Some(p) = self.fit(bytes) {
                return p;
            }
            if let Some(b) = self.block.get()
                && let Some((start, end)) = b.hole(self.line.get(), epoch)
            {
                self.line.set(end);
                self.enter(b.line(start), b.line(end));
                continue;
            }
            self.block.set(Some(acquire()));
            self.line.set(Block::FIRST_LINE);
            self.enter(null_mut(), null_mut());
        }
    }
}

/// A new object's mark: equals no epoch (epochs start at 1) ⇒ young
const YOUNG: u32 = 0;

/// Top bit of the handshake word: concurrent marking is about to start, new scopes wait first
const REQUEST: u64 = 1 << 63;

/// Inside scope: increment the entry count on the way in (waiting first if a marking request is pending) and decrement on the way out (also on panic).
struct Inside<'h, 'heap>(&'h Heap<'heap>);

/// Dropped only when concurrent marking panics (see [`Heap::check_whole`]).
struct Broken<'h>(&'h AtomicBool);

impl Drop for Broken<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

impl<'h, 'heap> Inside<'h, 'heap> {
    fn enter(heap: &'h Heap<'heap>) -> Self {
        let mut word = heap.gate.load(Ordering::Acquire);
        loop {
            if word & REQUEST != 0 {
                heap.door.wait(|| heap.gate.load(Ordering::Acquire) & REQUEST == 0);
                word = heap.gate.load(Ordering::Acquire);
                continue;
            }
            match heap.gate.compare_exchange_weak(word, word + 1, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return Self(heap),
                Err(now) => word = now,
            }
        }
    }
}

impl Drop for Inside<'_, '_> {
    fn drop(&mut self) {
        // The last one out, and someone waits for that
        if self.0.gate.fetch_sub(1, Ordering::AcqRel) == REQUEST | 1 {
            self.0.door.ring();
        }
    }
}

/// A scope: a stretch of work on a heap in which objects do not move unless the scope itself collects. Scopes nest: the heap is the outermost, and every scope
/// derives smaller ones with [`Scope::scope`] (the same struct, a shorter life).
///
/// - A [`ScopeLocal`] is a direct pointer borrowed from the scope it came from. Collecting in a scope, or deriving a smaller one, borrows the scope mutably,
///   so every `ScopeLocal` of it (and of every scope around it) is dead by then; the compiler checks this.
/// - A [`ScopeGlobal`] is a root: carry an object out to an enclosing scope with [`Scope::scope_out`] and back in with [`Scope::scope_in`]; collections rewrite it.
///
/// A scope from [`Heap::scope`] holds the heap exclusively and may collect ([`Scope::collect`] and friends). One from [`Heap::scope_shared`] can run on several
/// threads at once and must not collect (it panics).
///
/// A direct pointer does not survive a collection in its scope:
///
/// ```compile_fail
/// use paragc::{Heap, Trace};
/// #[derive(Trace)]
/// struct X(u64);
/// Heap::new(std::num::NonZeroUsize::MIN, |mut heap| heap.scope(|s| {
///     let x = s.alloc(X(1));
///     s.collect();
///     x.0
/// }));
/// ```
///
/// nor does it leave its scope without a root:
///
/// ```compile_fail
/// use paragc::{Heap, Trace};
/// #[derive(Trace)]
/// struct X(u64);
/// Heap::new(std::num::NonZeroUsize::MIN, |mut heap| {
///     let x = heap.scope(|s| s.alloc(X(1)));
///     heap.collect();
///     x.0
/// });
/// ```
///
/// and objects of two heaps never mix:
///
/// ```compile_fail
/// use paragc::{Heap, Slot, Trace};
/// #[derive(Trace)]
/// struct N<'heap, 'scope>(Slot<'heap, 'scope, N<'heap, 'scope>>);
/// let t = std::num::NonZeroUsize::MIN;
/// Heap::new(t, |a| Heap::new(t, |b| a.scope_shared(|sa| b.scope_shared(|sb| {
///     let x = sa.alloc(N(Slot::default()));
///     let y = sb.alloc(N(Slot::default()));
///     y.0.set(sb, Some(x));
/// }))));
/// ```
pub struct Scope<'heap, 'life> {
    heap: NonNull<Heap<'heap>>,
    tlab: NonNull<Tlab>,
    /// Holds the heap exclusively, so it may collect
    exclusive: bool,
    /// The epoch being marked concurrently, for the write barrier and black allocation (refreshed after collecting)
    marking: Cell<Option<NonZeroU32>>,
    _brand: PhantomData<(&'life mut Heap<'heap>, Invariant<'life>)>,
}

impl<'heap> Scope<'heap, '_> {
    #[inline]
    fn heap(&self) -> &Heap<'heap> {
        // SAFETY: the scope borrows the heap for its whole life
        unsafe { self.heap.as_ref() }
    }

    #[inline]
    fn tlab(&self) -> &Tlab {
        // SAFETY: the allocation buffer is owned by the outermost scope and outlives every scope derived from it
        unsafe { self.tlab.as_ref() }
    }

    /// Heap statistics ([`Heap::stats`]): collections run only while no scope exists, so the numbers do not change under the scope.
    pub fn stats(&self) -> Stats {
        self.heap().stats()
    }

    /// The kind of the last collection ([`Heap::last_collection`]).
    pub fn last_collection(&self) -> Option<CollectionKind> {
        self.heap().last
    }

    /// Stick the object's reference count: from now on only tracing reclaims it. Call when storing it as an ephemeron key or value (see [`crate::Ephemerons`]):
    /// release by count runs in the background and could not remove the entry first, and young collections do not trace old tables.
    pub fn stick<T: Trace>(&self, gc: ScopeLocal<'heap, '_, T>) {
        let header = gc.header();
        // SAFETY: a live object of this heap
        unsafe { &*header }.rc_stick_once(self.heap().rc_parity.load(Ordering::Acquire));
    }

    /// Whether this scope falls within concurrent marking (write barrier and black allocation in effect).
    pub fn is_marking(&self) -> bool {
        self.marking.get().is_some()
    }

    /// [`Heap::used`] from inside a scope.
    pub fn used(&self) -> usize {
        self.heap().used()
    }

    /// [`Heap::su_current`] from inside a scope, with everything this scope allocated.
    pub fn su_current(&self) -> SuUsage {
        self.count_cut();
        self.heap().su_current()
    }

    /// [`Heap::effective`] from inside a scope, with everything this scope allocated.
    pub fn effective(&self) -> usize {
        self.count_cut();
        self.heap().effective()
    }

    fn count_cut(&self) {
        self.heap().units.footprint().small_made(self.tlab().cut());
    }

    /// [`Heap::set_su_level`] from inside a scope.
    pub fn set_su_level(&self, watch: u32, level: usize, su: Option<NonZeroUsize>) -> bool {
        self.heap().set_su_level(watch, level, su)
    }

    /// [`Heap::external`] from inside a scope.
    pub fn external(&self) -> usize {
        self.heap().external()
    }

    /// [`Heap::request_collect`] from inside a scope.
    pub fn request_collect(&self) -> bool {
        self.heap().request_collect()
    }

    /// [`Heap::charge_external`] from inside a scope.
    pub fn charge_external(&self, bytes: usize) -> ExternalCharge {
        self.heap().charge_external(bytes)
    }

    /// [`Heap::charge_held`] from inside a scope.
    pub fn charge_held(&self, bytes: usize) -> ExternalCharge {
        self.heap().charge_held(bytes)
    }

    /// [`Heap::is_charged`] from inside a scope.
    pub fn is_charged(&self, charge: &ExternalCharge) -> bool {
        self.heap().is_charged(charge)
    }

    /// [`Heap::taken_since_collection`] from inside a scope.
    pub fn taken_since_collection(&self) -> usize {
        self.heap().taken_since_collection()
    }

    /// [`Heap::set_collect_threshold`] from inside a scope.
    pub fn set_collect_threshold(&self, bytes: Option<NonZeroUsize>) {
        self.heap().set_collect_threshold(bytes);
    }

    /// Derive a smaller scope. Every [`ScopeLocal`] of this scope is dead inside it; carry objects in with [`ScopeGlobal`]s.
    pub fn scope<R>(&mut self, f: impl for<'inner> FnOnce(&mut Scope<'heap, 'inner>) -> R) -> R {
        let mut inner = Scope { heap: self.heap, tlab: self.tlab, exclusive: self.exclusive, marking: Cell::new(self.marking.get()), _brand: PhantomData };
        let r = f(&mut inner);
        self.marking.set(inner.marking.get());
        r
    }

    /// [`Heap::collect`] from inside the scope: only [`ScopeGlobal`]s (and [`ScopeGlobal`]s) survive into what follows.
    pub fn collect(&mut self) {
        self.collecting(Heap::collect);
    }

    /// [`Heap::collect_young`] from inside the scope.
    pub fn collect_young(&mut self) {
        self.collecting(Heap::collect_young);
    }

    /// [`Heap::collect_if_needed`] from inside the scope.
    pub fn collect_if_needed(&mut self) -> bool {
        self.collecting(Heap::collect_if_needed)
    }

    /// [`Heap::snapshot`] from inside the scope.
    pub fn snapshot(&mut self) -> Snapshot {
        self.collecting(Heap::snapshot)
    }

    /// [`Heap::shrink`] from inside the scope.
    pub fn shrink(&mut self) {
        self.collecting(Heap::shrink);
    }

    fn collecting<R>(&mut self, f: impl FnOnce(&mut Heap<'heap>) -> R) -> R {
        assert!(self.exclusive, "a shared scope cannot collect (other threads may hold direct pointers)");
        // SAFETY: exclusive: the scope chain holds the heap mutably and &mut self ends every ScopeLocal; the buffer belongs to this thread
        let (heap, tlab) = unsafe { (self.heap.as_mut(), self.tlab.as_mut()) };
        tlab.flush_starts();
        heap.units.footprint().small_made(tlab.cut());
        // Also when a destructor panicked: the blocks of the buffer are swept by then
        let marking = &self.marking;
        heap.and_then(f, |heap| {
            tlab.adopt((heap.id(), heap.collections));
            marking.set(NonZeroU32::new(*heap.marking.get_mut()));
        })
    }

    /// Allocate an object.
    pub fn alloc<'s, T: Trace + 's>(&'s self, value: T) -> ScopeLocal<'heap, 's, T> {
        self.alloc_with(value, 0, |_| {})
    }

    /// Allocate an object with a stable identity: the [`Handle`] points at an entry of the heap's handle table, not at the object, so it stays the same when the object moves
    /// and can be compared, hashed and embedded in generated code by its [`Handle::id`]. Reading through it costs one extra load. The object stays alive while any object (or root) holding
    /// the handle is alive, and dies with them; its entry is then reused. Old objects that hold handles keep their targets until the next full collection.
    pub fn alloc_handle<'s, T: Trace + 's>(&'s self, value: T) -> Handle<'heap, 's, T> {
        self.handle_for(self.alloc(value))
    }

    /// As [`Scope::alloc_handle`], with `tail` bytes of plain data after the object (see [`Scope::alloc_tail`]).
    pub fn alloc_handle_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Handle<'heap, 's, T> {
        self.handle_for(self.alloc_tail(value, tail, fill))
    }

    /// An entry in the private handle table for a new object.
    fn handle_for<'s, T: Trace + 's>(&'s self, gc: ScopeLocal<'heap, 's, T>) -> Handle<'heap, 's, T> {
        let table = self.heap().handles();
        let entry = table.slot(table.claim(gc.header(), NO_HOLDER));
        // SAFETY: the entry lives in the heap's handle table (a segmented vector, never moved) and now holds this object
        unsafe { Handle::from_entry(entry) }
    }

    /// Allocate an object followed by `tail` bytes of plain data (no pointers: the collector never looks inside, and copies them with the object when it moves or is promoted).
    /// The tail starts `size_of::<T>()` bytes after the data pointer; `fill` writes all of it before the object is reachable. `T` keeps the tail's length itself.
    pub fn alloc_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> ScopeLocal<'heap, 's, T> {
        self.alloc_with(value, tail, fill)
    }

    /// As [`Scope::alloc_tail`], but a request too large for one object ([`MAX_OBJECT`] bytes with header and value) or a large object the system has no memory for
    /// is refused with an error. Nothing is taken, registered or counted then, and `value` is dropped.
    pub fn try_alloc_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<ScopeLocal<'heap, 's, T>, AllocError> {
        self.try_alloc_with(value, tail, fill)
    }

    /// As [`Scope::alloc_handle_tail`], refusing as [`Scope::try_alloc_tail`] does.
    pub fn try_alloc_handle_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<Handle<'heap, 's, T>, AllocError> {
        self.try_alloc_tail(value, tail, fill).map(|gc| self.handle_for(gc))
    }

    /// The infallible allocations: a request too large for one object panics before anything is taken; a large object the system has no memory for
    /// goes to the allocation error handler, as any Rust allocation does.
    fn alloc_with<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> ScopeLocal<'heap, 's, T> {
        match self.try_alloc_with(value, tail, fill) {
            Ok(gc) => gc,
            Err(AllocError::OutOfMemory { bytes }) => std::alloc::handle_alloc_error(Layout::from_size_align(bytes, GRANULE).expect("at most MAX_OBJECT")),
            Err(e @ AllocError::TooLarge { .. }) => panic!("{e}"),
        }
    }

    fn try_alloc_with<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<ScopeLocal<'heap, 's, T>, AllocError> {
        const { assert!(align_of::<T>() <= GRANULE, "object data alignment must not exceed 8 bytes") };
        let bytes = AllocError::checked(HEADER + size_of::<T>(), tail)?;
        let large = bytes > LARGE;
        let bytes = if large { Core::large_bytes(bytes) } else { bytes };
        let (p, run) = if large {
            let p = self.heap().pages.take_run(bytes).ok_or(AllocError::OutOfMemory { bytes })?;
            (p.as_ptr(), Some(p.cast::<Header>()))
        } else {
            (self.alloc_small(bytes), None)
        };
        // Normally: young (mark 0 ≠ the last completed epoch; it lives in a block swept before being handed out, or a new one, so the sweep in progress never touches it).
        // During concurrent marking: black allocation (marked with this round right away, together with its lines)
        let marking = self.marking.get();
        let mark = marking.map_or(YOUNG, NonZeroU32::get);
        if marking.is_some() {
            if !large {
                Block::containing(p).mark_lines(p, bytes, mark);
            }
            // Marking never scans black objects: record them so their edges are counted at the end (reference counting)
            self.heap().black.push(p.expose_provenance());
        }
        // SAFETY: p is new memory of bytes bytes, granule aligned, owned by this allocation
        unsafe {
            p.cast::<Header>().write(Header::new::<T>(&self.heap().pages.types, bytes, large, mark));
            let data = Header::data(p.cast()).cast::<T>();
            data.write(value);
            // Registered once header and value are written, before the tail: if `fill` panics, sweeping still frees the object (its tail is plain data)
            if let Some(p) = run {
                self.heap().publish_large(p, bytes);
            }
            fill(core::slice::from_raw_parts_mut(data.add(1).cast::<MaybeUninit<u8>>(), tail));
            Ok(ScopeLocal::from_data(data))
        }
    }

    fn alloc_small(&self, bytes: usize) -> *mut u8 {
        let heap = self.heap();
        let taking = |take: &dyn Fn() -> Block| {
            heap.units.footprint().small_made(self.tlab().cut());
            let b = take();
            heap.observe_su();
            b
        };
        let p = self.tlab().bump(bytes, heap.epoch, || taking(&|| heap.acquire()), |need| taking(&|| heap.acquire_for(need)));
        self.tlab().note_start(p);
        p
    }
}

/// Operations for this crate only: the trait lives in a private module and is not exported, so it is unreachable outside the crate.
pub trait ScopeInternal<'heap> {
    fn heap(&self) -> &Heap<'heap>;

    /// Write barrier. During concurrent marking: the overwritten old value is marked and greyed if not yet marked (snapshot at the beginning).
    /// Normally: when a young object (mark epoch not the last completed one) is written into a slot of an old object ([`RawSlot::is_young`] false), record the slot's address —
    /// that is the only way edges from old to young objects arise, and young collections start from these slots; slots in young objects need no record, as young collections reach them from the object. (During concurrent marking new objects are black and all old afterwards, so no record.)
    ///
    /// A counted slot (in an old object; young objects' slots are uncounted) written for the first time this round is also logged and settled at collection.
    fn written(&self, slot: &RawSlot, old: Option<*const Header>, new: Option<*const Header>);

    /// Read barrier (only during concurrent marking): a mutator got `h` from a weak reference; mark and grey it if not yet marked.
    fn reached(&self, h: *const Header);
}

impl<'heap> ScopeInternal<'heap> for Scope<'heap, '_> {
    #[inline]
    fn heap(&self) -> &Heap<'heap> {
        Scope::heap(self)
    }

    fn written(&self, slot: &RawSlot, old: Option<*const Header>, new: Option<*const Header>) {
        let addr = (&raw const *slot).expose_provenance();
        let marking = self.marking.get();
        if let Some(epoch) = marking
            && let Some(old) = old
        {
            self.heap().remember(old, epoch.get());
        }
        // Reference count logging: both normally and during concurrent marking (slots rewritten during marking are settled at the end)
        // SAFETY: new is the live object just written into the slot
        let lists = slot.note(marking.is_some(), || marking.is_none() && new.is_some_and(|new| !unsafe { &*new }.is_marked(self.heap().epoch)));
        if lists & REMEMBERED != 0 {
            self.heap().remembered.push(addr);
        }
        if lists & LOGGED != 0 {
            self.heap().rc_log.push(addr);
        }
    }

    fn reached(&self, h: *const Header) {
        if let Some(epoch) = self.marking.get() {
            self.heap().remember(h, epoch.get());
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/heap.rs"]
mod tests;
