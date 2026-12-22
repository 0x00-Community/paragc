//! Two kinds of heap: the private [`Heap`] / [`Scope`] and the public [`CrossHeap`] / [`CrossHeapScope`] (on a shared-memory file, multi-process), sharing the allocation buffer [`Tlab`].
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
//!
//! Public heaps: heaps on a shared-memory file. All heap state (superblock, type table, entry table, block state table, blocks) lives in the window; the process side holds only caches.
//!
//! Phase one (single process): several threads scope and bump-allocate at once; collection is stop-the-world parallel marking + parallel sweeping without moving objects. The handshake word is in the superblock,
//! so a heap mapped twice (two regions in one process, or across processes) is still mutually exclusive.
#[cfg(crossheap)]
use core::any::type_name;
use core::cell::Cell;
use core::marker::PhantomData;
use core::mem::MaybeUninit;
use core::num::{NonZeroU32, NonZeroUsize};
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
#[cfg(crossheap)]
use core::time::Duration;
#[cfg(crossheap)]
use std::fs::File;
#[cfg(crossheap)]
use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind, resume_unwind};
#[cfg(crossheap)]
use std::path::PathBuf;
use std::sync::Arc;

use crossbeam_deque::{Injector, Steal};
use crossbeam_utils::CachePadded;

use crate::Handle;
#[cfg(crossheap)]
use crate::handle::{CrossHeapBrand, CrossHeapGlobal, CrossHeapGlobalInternal, CrossHeapLocal, CrossHeapLocalInternal, EdgeMap, STAMP_MASK, Shared, Signature, WeakWord};
use crate::handle::{HandleInternal, Invariant, LOGGED, NO_HOLDER, REMEMBERED, RawSlot, RootTable, ScopeLocalInternal, Tag};
use crate::layout::Core;
#[cfg(crossheap)]
use crate::layout::State;
#[cfg(crossheap)]
use crate::layout::{ATTACH_CAP, ATTACH_OFF, Attachment, BlockState, Entry, Kind, MAP_CAP, PAGE, PHEADER, PHeader, Segment, Super, TYPE_CAP, TypeEntry, WindowLayout};
use crate::layout::{
    BLOCK, Block, EVACUATE_LIVE, EVACUATE_MAX, EVACUATE_MIN, FRAG_DEN, FRAG_NUM, GRANULE, GROWTH, HEADER, Header, LARGE, LINE, MAX_EPOCH, MAX_OBJECT, MIN_SPARE_BLOCKS, MIN_TRIGGER, OVERFLOW_TRIES, Pages, WARM_CYCLES, YOUNG_COPY_DEN, YOUNG_COPY_NUM, YOUNG_PER_FULL, YOUNG_PER_FULL_RC,
};
use crate::mark::Marking;
#[cfg(crossheap)]
use crate::mark::{Marker, Member};
#[cfg(crossheap)]
use crate::shm::{Liveness, Process, REGION, Region, Registry, Space, WINDOW, WINDOWS};
use crate::snapshot::Snapshot;
use crate::storageunit::{ExternalCharge, Footprint, StorageUnits, SuEvent, SuTrigger, SuUsage};
use crate::sweep::{Large, Outcome, Releaser, Sink, Sweeper};
use crate::sync::{Bell, Panics, Pool, SegVec};
#[cfg(crossheap)]
use crate::sync::{FutexWord, Retry, Stack};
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
    /// The cross-heap used as the old generation ([`Heap::attach_cross_heap`])
    #[cfg(crossheap)]
    cross: Option<CrossHeap<'static>>,
    /// A private object was written into a cross-heap object since the last young collection
    #[cfg(crossheap)]
    promotion_pending: AtomicBool,
    /// Pinned slots: slots (addresses) of cross-heap objects pointing at private objects that were not promoted. Their targets are roots of the private heap, never move in a full
    /// collection and are never released by count; a full collection recomputes the set from the live cross-heap objects
    #[cfg(crossheap)]
    pins: Vec<usize>,
    /// Pinned slots found by the workers of a young collection
    #[cfg(crossheap)]
    pinning: Injector<usize>,
    /// Handle entries in the cross-heap ([`Scope::alloc_shared_handle`]) still pointing at a private object (entry addresses): roots until the object is promoted and the entry rewritten
    #[cfg(crossheap)]
    pending_handles: Injector<usize>,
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
            #[cfg(crossheap)]
            cross: None,
            #[cfg(crossheap)]
            promotion_pending: AtomicBool::new(false),
            #[cfg(crossheap)]
            pins: Vec::new(),
            #[cfg(crossheap)]
            pinning: Injector::new(),
            #[cfg(crossheap)]
            pending_handles: Injector::new(),
        }
    }

    /// A private object was written into a cross-heap object since the last young collection: it is visible to other processes only after the next
    /// young collection promotes it (call [`Heap::collect_young`] when a turn ends).
    #[cfg(crossheap)]
    pub fn promotion_pending(&self) -> bool {
        self.promotion_pending.load(Ordering::Acquire)
    }

    /// Attach a cross-heap created by this process as the old generation: from then on, every young collection moves surviving shareable young objects (allocated with [`Scope::alloc_shared`])
    /// into `cross` and rewrites every place in the private heap that points at them; a full collection ([`Heap::collect`]) collects `cross` together with the private heap —
    /// edges from the private heap are its roots. From now on `cross` is collected only by this private heap (its `collect` does nothing when called elsewhere).
    ///
    /// `cross` must be created in the fixed-address region ([`crate::CrossHeapSpace::reserve_fixed`]) so absolute addresses stored in objects are valid in every process.
    /// Shareable objects may only point at shareable objects: promotion panics on an edge to a non-shareable object. Concurrent marking and `collect_group` are not supported once attached.
    #[cfg(crossheap)]
    pub fn attach_cross_heap(&mut self, cross: &CrossHeap<'_>) -> io::Result<()> {
        let inner = &cross.0;
        if !inner.space.is_fixed() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "a cross-heap used as the old generation must be created in the fixed-address region (CrossHeapSpace::reserve_fixed)"));
        }
        if self.cross.is_some() {
            return Err(io::Error::new(io::ErrorKind::AlreadyExists, "a cross-heap is already attached"));
        }
        inner.take_over()?;
        inner.sup().owner_only.store(1, Ordering::Release);
        self.cross = Some(CrossHeap(Arc::clone(inner), PhantomData));
        Ok(())
    }

    /// The owner collects the cross-heap too (private marking done, not yet swept): the roots are the cross-heap's own entries, the cross-heap edges traced by the private heap (`crossing`)
    /// and private root-table slots pointing into the cross-heap; afterwards private weak-table slots pointing at dead cross-heap objects are cleared.
    #[cfg(crossheap)]
    fn collect_cross(&mut self, crossing: &Injector<usize>) {
        let Some(cross) = &self.cross else { return };
        let mut extra = Self::drain(crossing);
        // SAFETY: &mut self ⇒ no mutators
        unsafe { self.roots.crossing(|p| extra.push(p.addr())) };
        extra.sort_unstable();
        extra.dedup();
        let (epoch, pins) = cross.0.collect_owned(&extra, *self.shrinking.get_mut());
        // SAFETY: no mutators
        unsafe { self.weaks.clear_crossed(|p| Inner::survived(p, epoch)) };
        // SAFETY: as above
        unsafe { self.handles.reap_crossed(|p| Inner::survived(p, epoch)) };
        let parity = *self.rc_parity.get_mut();
        self.settle_pins(pins, parity);
    }

    /// The pinned slots after marking (`replace`: the set recomputed by collecting the cross-heap): add the ones found by promotion, drop the ones no longer pointing at a private object,
    /// and stick the targets' counts (cross-heap slots are not counted, so counting must never release a pinned target).
    #[cfg(crossheap)]
    fn settle_pins(&mut self, replace: Option<Vec<usize>>, parity: bool) {
        let found = Self::drain(&self.pinning);
        if let Some(pins) = replace {
            self.pins = pins;
        }
        self.pins.extend(found);
        self.pins.sort_unstable();
        self.pins.dedup();
        self.pins.retain(|&addr| {
            // SAFETY: a slot of a cross-heap object not swept since it was pinned (only the owner collects the cross-heap, and every such collection recomputes the set)
            let target = unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(addr) }.current();
            // SAFETY: the target is alive: a root of this collection
            target.inspect(|&h| unsafe { &*h }.rc_stick(parity)).is_some()
        });
    }

    /// The current targets of the pinned slots, and of the handle entries still pointing at private objects.
    #[cfg(crossheap)]
    fn pinned_targets(&self) -> Vec<*const Header> {
        let pending = Self::drain(&self.pending_handles);
        // SAFETY: as in settle_pins
        let mut out: Vec<*const Header> = self.pins.iter().filter_map(|&addr| unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(addr) }.current()).collect();
        for e in pending {
            out.push(core::ptr::with_exposed_provenance(Self::handle_entry(e).load(Ordering::Acquire)));
            self.pending_handles.push(e);
        }
        out
    }

    /// Take the pending handle entries and their objects' headers.
    #[cfg(crossheap)]
    fn take_pending_handles(&self) -> (Vec<usize>, Vec<*const Header>) {
        let pending = Self::drain(&self.pending_handles);
        let roots = pending.iter().map(|&e| core::ptr::with_exposed_provenance(Self::handle_entry(e).load(Ordering::Acquire))).collect();
        (pending, roots)
    }

    /// The header word of a cross-heap handle entry (its first field).
    #[cfg(crossheap)]
    fn handle_entry<'a>(entry: usize) -> &'a AtomicUsize {
        // SAFETY: a handle entry of the attached cross-heap (alive as long as it), whose first field is the header address (cross-heaps exist only on 64-bit Linux)
        unsafe { &*core::ptr::with_exposed_provenance::<AtomicUsize>(entry) }
    }

    /// After a young collection marked with `epoch`: point the pending handle entries at their objects' new places; the ones still private stay pending.
    #[cfg(crossheap)]
    fn settle_handles(&self, pending: &[usize], epoch: u32) {
        for &e in pending {
            let word = Self::handle_entry(e);
            let old = core::ptr::with_exposed_provenance::<Header>(word.load(Ordering::Acquire));
            let new = Header::survivor(old, epoch).expect("a pending handle entry is a root");
            word.store(new.expose_provenance(), Ordering::Release);
            if !Region::holds_fixed(new.addr()) {
                self.pending_handles.push(e);
            }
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
        #[cfg(crossheap)]
        assert!(self.cross.is_none(), "concurrent marking is not supported with a cross-heap attached");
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
        Marking::seed(&self.grey, &roots, epoch);
        // Handles are copied around as plain values with no barrier, so the snapshot cannot tell which entries lose their last holder meanwhile: every entry is a root this round
        // SAFETY: as above
        Marking::seed(&self.grey, &unsafe { self.handles.settle() }, epoch);
        self.gate.fetch_and(!REQUEST, Ordering::AcqRel);
        self.door.ring();
        // The snapshot is all there is to mark: what is allocated from now on is black
        let broken = Broken(&self.broken);
        let team = self.pool.team(self.extent());
        Marking::new(team.len(), epoch, &self.grey).counting(Some(parity)).logging(&self.rc_log).run(&team);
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
            match self.sweeper.sweep_next_block(self.units.footprint(), &self.panics) {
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
            Releaser::new(&self.decs, &self.dirty, self.units.footprint(), &self.panics, self.epoch, self.rc_parity.load(Ordering::Acquire), parallel_drop).run(&self.pool, self.extent());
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
        // With a cross-heap attached: every shareable young object must move over (including ones pointed to directly by old objects, with remembered slots rewritten)
        #[cfg(crossheap)]
        let mode = if self.cross.is_some() { YoungEvacuation::Full } else { mode };
        #[cfg(crossheap)]
        let cross = self.cross.as_ref().map(|c| Arc::clone(&c.0));
        // Stay inside the cross-heap's door while promoting (like the other threads of this process and the mutators of other processes)
        #[cfg(crossheap)]
        let _inside = cross.as_deref().map(Gate::enter);
        let remembered = self.take_remembered();
        #[cfg(crossheap)]
        self.promotion_pending.store(false, Ordering::Release);
        #[cfg(crossheap)]
        let (pending, handle_roots) = self.take_pending_handles();
        let counting = *self.rc_valid.get_mut();
        let parity = *self.rc_parity.get_mut();
        let team = self.pool.team(self.blocks.len() + self.large.len());
        // While a promoted object is scanned, each of its edges is incremented (young objects' edges are counted from promotion on)
        let mark = Marking::new(team.len(), epoch, &self.grey).counting(counting.then_some(parity)).ephemerons(self.young_ephemerons()).young();
        let moved = AtomicUsize::new(0);
        if mode == YoungEvacuation::Off {
            // SAFETY: &mut self ⇒ no mutators
            Marking::seed(&self.grey, &unsafe { self.roots.settle() }, epoch);
            // Old objects store handles with no barrier, so no remembered slot records an old object holding a young object's handle: every entry is a root of a young collection
            // SAFETY: as above
            Marking::seed(&self.grey, &unsafe { self.handles.settle() }, epoch);
            Marking::seed_slots(&self.grey, &remembered, epoch);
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
            Marking::seed(&self.grey, &pinned, epoch);
            let slots: &[usize] = if mode == YoungEvacuation::Full {
                &remembered
            } else {
                // Objects pointed to directly by old objects are marked in place too
                Marking::seed_slots(&self.grey, &remembered, epoch);
                &[]
            };
            let mark = mark.evacuating(&self.roots, &self.available, &self.blocks, &self.pages, &moved, epoch).relocating_slots(slots).relocating_handles(&self.handles);
            #[cfg(crossheap)]
            let mark = mark.promoting(cross.as_deref(), &self.pinning).handle_roots(&handle_roots);
            mark.run(&team);
        }
        drop(team);
        #[cfg(crossheap)]
        self.settle_pins(None, parity);
        #[cfg(crossheap)]
        self.settle_handles(&pending, epoch);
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

    /// Whether a young collection treats ephemeron keys as weak: yes, except while promoting into a cross-heap (kept strongly there, like keys in other heaps).
    #[cfg_attr(not(crossheap), expect(clippy::unused_self, reason = "no cross-heap without crossheap"))]
    fn young_ephemerons(&self) -> bool {
        #[cfg(crossheap)]
        return self.cross.is_none();
        #[cfg(not(crossheap))]
        true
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
        // With a cross-heap attached: first run a young collection to promote shareable young objects (a full collection would mark them old, and they would never be promoted after that)
        #[cfg(crossheap)]
        if self.cross.is_some() {
            self.collect_young();
        }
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
    /// meanwhile, and a round of concurrent marking under way is finished first. Objects in a cross-heap are left out.
    pub fn snapshot(&mut self) -> Snapshot {
        // Garbage made during a concurrent round outlives it, and would count without being listed
        if *self.marking.get_mut() != 0 {
            self.finish_marking();
        }
        self.collect();
        // SAFETY: &mut self ⇒ no mutators
        let roots = unsafe { self.roots.settle() };
        #[cfg(crossheap)]
        let roots = roots.into_iter().chain(self.pinned_targets());
        // SAFETY: the roots of this heap, held exclusively, right after a collection
        unsafe { Snapshot::take(roots) }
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
        #[cfg(crossheap)]
        let pinned = self.pinned_targets();
        #[cfg(not(crossheap))]
        let pinned: Vec<*const Header> = Vec::new();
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
            // Targets of pinned slots do not move either: the cross-heap slots pointing at them are not rewritten by a full collection
            for &h in &pinned {
                pin(h);
            }
        }
        // Black objects from concurrent marking: marked but never scanned, so they go on the grey queue for the final marking to scan once (only for counting)
        for addr in Self::drain(&self.black) {
            self.grey.push(addr);
        }
        #[cfg(crossheap)]
        let crossing = Injector::new();
        // Ephemeron keys are weak only stop-the-world: concurrent marking (and the end of it) keeps them strongly
        let mark = Marking::new(team.len(), epoch, &self.grey).counting(count).ephemerons(!concurrent);
        #[cfg(crossheap)]
        let mark = mark.crossing(self.cross.is_some().then_some(&crossing));
        let moved = AtomicUsize::new(0);
        Marking::seed(&self.grey, &pinned, epoch);
        if evacuate > 0 {
            mark.evacuating(&self.roots, &targets, &self.blocks, &self.pages, &moved, self.epoch).run(&team);
        } else {
            if marking == 0 {
                Marking::seed(&self.grey, &roots, epoch);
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
        #[cfg(crossheap)]
        self.collect_cross(&crossing);
        self.end_full(epoch, (evacuate, moved.into_inner()));
    }

    /// Bookkeeping at the start of a full collection (exclusive): full marking re-marks lines and finds every live object, so dirty blocks and the remembered set are no longer needed;
    /// a stop-the-world one flips the count parity here (slots logged before marking: if their object is alive it is scanned and switched to the current value; if dead, nothing to do).
    fn begin_full(&mut self, concurrent: bool) {
        *self.broken.get_mut() = true;
        drop(Self::drain(&self.dirty));
        let remembered = self.take_remembered();
        // Remembered slots of cross-heap objects still pointing at private objects: the full marking does not scan cross-heap objects, so they must be pinned
        #[cfg(crossheap)]
        self.pins.extend(remembered.into_iter().filter(|&addr| Region::holds_fixed(addr)));
        #[cfg(not(crossheap))]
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
            // Slots in cross-heap objects do not carry the flag
            #[cfg(crossheap)]
            if Region::holds_fixed(addr) {
                continue;
            }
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
            Marking::seed(&h.grey, &roots, epoch);
            epochs.push(epoch);
        }
        let found = Injector::new();
        loop {
            for (h, &epoch) in heaps.iter().zip(&epochs) {
                if h.grey.is_empty() {
                    continue;
                }
                let team = h.pool.team(h.blocks.len() + h.large.len());
                Marking::new(team.len(), epoch, &h.grey).counting(Some(h.rc_parity.load(Ordering::Acquire))).grouping(&found).run(&team);
            }
            for (table, header) in Self::drain(&found) {
                // Heaps outside the group are not part of this collection; their entries are their own roots, nothing to do
                if let Some(j) = ids.iter().position(|&id| id == table) {
                    Marking::seed(&heaps[j].grey, &[core::ptr::with_exposed_provenance(header)], epochs[j]);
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
    /// Public heaps: the last allocation's (address of the type name, type number)
    last: Cell<Option<(usize, u32)>>,
    /// Start bits not yet written into the block: (a word of the start bitmap, bits to set). Consecutive objects mostly fall in the same word, so they are gathered and written at once when the word changes,
    /// instead of one atomic RMW per object. Between two collections the block belongs to this buffer only; start bits are read only during pauses (when every scope has ended and written them),
    /// and concurrent release by reference counting only clears other (old objects') bits, so writing late does no harm
    starts: Cell<(*const AtomicU64, u64)>,
}

impl Default for Tlab {
    fn default() -> Self {
        Self { owner: Cell::default(), main: Bump::default(), overflow: Bump::default(), last: Cell::default(), starts: Cell::new((core::ptr::null(), 0)) }
    }
}

// SAFETY: the pointers refer to blocks it owns exclusively; after moving to another thread that thread owns them
unsafe impl Send for Tlab {}

impl Tlab {
    /// The heap changed or collected (`owner` = (heap, collection count)): the old blocks were swept and reclassified, so drop them; the type number cache of the same heap stays.
    fn adopt(&mut self, owner: (usize, u64)) {
        self.flush_starts();
        if self.owner.get() != owner {
            let last = if self.owner.get().0 == owner.0 { self.last.get() } else { None };
            *self = Self { owner: Cell::new(owner), last: Cell::new(last), ..Self::default() };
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
        #[cfg(crossheap)]
        if Region::holds_fixed(header.addr()) {
            return;
        }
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
        self.alloc_with(value, Header::new::<T>, 0, |_| {})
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

    /// Allocate a shareable object behind a handle whose entry lives in the attached cross-heap (in the private handle table when none is attached): the handle's identity is then the same
    /// in every process, and cross-heap objects may hold it ([`HandleSlot`] fields). Until a young collection promotes the object the entry is a root and holds its private address.
    #[cfg(crossheap)]
    pub fn alloc_shared_handle<'s, T: Trace + Shared + 's>(&'s self, value: T) -> Handle<'heap, 's, T> {
        self.shared_handle_for(self.alloc_shared(value))
    }

    /// As [`Scope::alloc_shared_handle`], with `tail` bytes of plain data after the object (see [`Scope::alloc_tail`]).
    #[cfg(crossheap)]
    pub fn alloc_shared_handle_tail<'s, T: Trace + Shared + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Handle<'heap, 's, T> {
        self.shared_handle_for(self.alloc_shared_tail(value, tail, fill))
    }

    /// A handle entry in the attached cross-heap (the private handle table when none is attached) for a new shareable object.
    #[cfg(crossheap)]
    fn shared_handle_for<'s, T: Trace + Shared + 's>(&'s self, gc: ScopeLocal<'heap, 's, T>) -> Handle<'heap, 's, T> {
        let Some(cross) = &self.heap().cross else {
            return self.handle_for(gc);
        };
        let entry = cross.0.claim_handle_entry(gc.header().addr());
        self.heap().pending_handles.push(entry.addr());
        // SAFETY: a cross-heap entry has the private entry's layout where a handle reads it (the header address first) and lives as long as the cross-heap
        unsafe { Handle::from_entry(&*entry.cast::<crate::handle::Entry>()) }
    }

    /// Allocate an object followed by `tail` bytes of plain data (no pointers: the collector never looks inside, and copies them with the object when it moves or is promoted).
    /// The tail starts `size_of::<T>()` bytes after the data pointer; `fill` writes all of it before the object is reachable. `T` keeps the tail's length itself.
    pub fn alloc_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> ScopeLocal<'heap, 's, T> {
        self.alloc_with(value, Header::new::<T>, tail, fill)
    }

    /// Allocate a shareable object (its type is also [`Shared`], with no destructor): when a cross-heap is attached ([`Heap::attach_cross_heap`]),
    /// it is promoted into the cross-heap once it survives a young collection, and other processes can find it by signature or weak reference. Its edges may only point at shareable objects.
    #[cfg(crossheap)]
    pub fn alloc_shared<'s, T: Trace + Shared + 's>(&'s self, value: T) -> ScopeLocal<'heap, 's, T> {
        self.alloc_with(value, Header::new_shared::<T>, 0, |_| {})
    }

    /// [`Scope::alloc_tail`] for a shareable object: the tail goes with it into the cross-heap.
    #[cfg(crossheap)]
    pub fn alloc_shared_tail<'s, T: Trace + Shared + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> ScopeLocal<'heap, 's, T> {
        self.alloc_with(value, Header::new_shared::<T>, tail, fill)
    }

    /// As [`Scope::alloc_tail`], but a request too large for one object ([`MAX_OBJECT`] bytes with header and value) or a large object the system has no memory for
    /// is refused with an error. Nothing is taken, registered or counted then, and `value` is dropped.
    pub fn try_alloc_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<ScopeLocal<'heap, 's, T>, AllocError> {
        self.try_alloc_with(value, Header::new::<T>, tail, fill)
    }

    /// As [`Scope::alloc_handle_tail`], refusing as [`Scope::try_alloc_tail`] does.
    pub fn try_alloc_handle_tail<'s, T: Trace + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<Handle<'heap, 's, T>, AllocError> {
        self.try_alloc_tail(value, tail, fill).map(|gc| self.handle_for(gc))
    }

    /// As [`Scope::alloc_shared_tail`], refusing as [`Scope::try_alloc_tail`] does.
    #[cfg(crossheap)]
    pub fn try_alloc_shared_tail<'s, T: Trace + Shared + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<ScopeLocal<'heap, 's, T>, AllocError> {
        self.try_alloc_with(value, Header::new_shared::<T>, tail, fill)
    }

    /// As [`Scope::alloc_shared_handle_tail`], refusing as [`Scope::try_alloc_tail`] does.
    #[cfg(crossheap)]
    pub fn try_alloc_shared_handle_tail<'s, T: Trace + Shared + 's>(&'s self, value: T, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<Handle<'heap, 's, T>, AllocError> {
        self.try_alloc_shared_tail(value, tail, fill).map(|gc| self.shared_handle_for(gc))
    }

    /// The infallible allocations: a request too large for one object panics before anything is taken; a large object the system has no memory for
    /// goes to the allocation error handler, as any Rust allocation does.
    fn alloc_with<'s, T: Trace + 's>(&'s self, value: T, header: fn(usize, bool, u32) -> Header, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> ScopeLocal<'heap, 's, T> {
        match self.try_alloc_with(value, header, tail, fill) {
            Ok(gc) => gc,
            Err(AllocError::OutOfMemory { bytes }) => std::alloc::handle_alloc_error(Large::layout(bytes)),
            Err(e @ AllocError::TooLarge { .. }) => panic!("{e}"),
        }
    }

    fn try_alloc_with<'s, T: Trace + 's>(&'s self, value: T, header: fn(usize, bool, u32) -> Header, tail: usize, fill: impl FnOnce(&mut [MaybeUninit<u8>])) -> Result<ScopeLocal<'heap, 's, T>, AllocError> {
        const { assert!(align_of::<T>() <= GRANULE, "object data alignment must not exceed 8 bytes") };
        let bytes = AllocError::checked(HEADER + size_of::<T>(), tail)?;
        let large = bytes > LARGE;
        let bytes = if large { Core::large_bytes(bytes) } else { bytes };
        let (p, run) = if large {
            let p = Large::alloc(bytes).ok_or(AllocError::OutOfMemory { bytes })?;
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
            p.cast::<Header>().write(header(bytes, large, mark));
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
        // A slot inside a cross-heap object: no counting. A private object written into it stays a private address (other processes read it as empty) until the next young collection
        // promotes it and rewrites the slot through the remembered set
        #[cfg(crossheap)]
        if Region::holds_fixed(addr) {
            if new.is_some() {
                assert!(self.heap().cross.is_some(), "writing a private object into a cross-heap object needs a cross-heap attached (Heap::attach_cross_heap)");
                self.heap().remembered.push(addr);
                self.heap().promotion_pending.store(true, Ordering::Release);
            }
            return;
        }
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

/// When waiting for others (the collector, threads inside a scope), wake up this often to check whether their process is still alive
#[cfg(crossheap)]
const POLL: Duration = Duration::from_millis(10);
/// [`Attachment::pid`]: someone is cleaning up this dead attachment (keeps two collectors from returning its entries twice)
#[cfg(crossheap)]
const REAPING: u32 = u32::MAX;
/// Before claiming a collection, wait at most this many rounds (each [`POLL`]) for mutators held at the door to get in
#[cfg(crossheap)]
const YIELD_ROUNDS: usize = 10;
/// The longest a collector waits for scope to empty; if it does not, give up the request and try again later: when a thread inside A's scope enters B,
/// two collectors (or a group collection) holding A and B would wait on each other forever, and giving up the request breaks that
#[cfg(crossheap)]
const PATIENCE: Duration = Duration::from_millis(50);
/// Top bit of [`Entry::holder`]: the holder is another public heap (the low bits are its heap number and [`Entry::holder_incarnation`] its identity), not an attachment (slot + 1)
#[cfg(crossheap)]
pub const HEAP_HOLDER: u32 = 1 << 31;
/// [`Entry::holder`]: the holder heap is in the same directory as this heap (the same heap-number registry), so its liveness can be judged by directory and its registrations returned once it dies
#[cfg(crossheap)]
pub const SAME_DIR: u32 = 1 << 30;
/// The heap number bits of [`Entry::holder`]
#[cfg(crossheap)]
const HOLDER_INDEX: u32 = SAME_DIR - 1;
/// [`Entry::holder`] of a handle entry ([`crate::Scope::alloc_shared_handle`]): `ptr` holds the handle object's absolute header address (as in a private heap's handle table), not a public offset,
/// and the entry is not a root (the handle object lives while handles to it are traced). No heap has this number, and without [`SAME_DIR`] no cleanup takes it for a dead heap's registration
#[cfg(crossheap)]
pub const HANDLE_HOLDER: u32 = HEAP_HOLDER | HOLDER_INDEX;
/// How often `try_scope` checks again that the owner is still there (reading /proc)
#[cfg(crossheap)]
const ALIVE_RECHECK: Duration = Duration::from_millis(10);
/// Blocks taken at once while sweeping
#[cfg(crossheap)]
const SWEEP_BATCH: usize = 16;
/// SplitMix64 mixes the birth stamp: the golden-ratio constant the epoch is multiplied by
#[cfg(crossheap)]
const SPLITMIX_GAMMA: u64 = 0x9e37_79b9_7f4a_7c15;
/// Right shifts of SplitMix64's final three steps
#[cfg(crossheap)]
const SPLITMIX_SHIFTS: [u32; 3] = [30, 27, 31];
/// Multipliers of SplitMix64's final two steps
#[cfg(crossheap)]
const SPLITMIX_MULS: [u64; 2] = [0xbf58_476d_1ce4_e5b9, 0x94d0_49bb_1331_11eb];
/// What backs a window.
#[cfg(crossheap)]
pub enum Backing {
    /// A file on a shared-memory file system; `owner` = created by this handle (this process is the owner): on drop the heap dies and the file and marker are deleted (unless persisted).
    /// Heaps opened from a descriptor passed by someone else have no path ([`crate::CrossHeapSpace::open_fd`])
    File { file: File, path: Option<PathBuf>, owner: bool },
    /// Shared anonymous memory (this process only)
    Anonymous,
}

#[cfg(crossheap)]
impl Backing {
    /// Make `[offset, offset + len)` of the window usable (a file is extended; anonymous memory already is).
    fn commit(&self, offset: usize, len: usize) {
        if let Self::File { file, .. } = self {
            Region::commit(file, offset, len).expect("the file system holding the public heap is full");
        }
    }

    /// Give `[offset, offset + len)` of the window (counted from `window`) back to the system: a hole punched in a file (the length stays and it reads as zeros), `MADV_REMOVE` for anonymous memory.
    /// Best effort: left alone when the file system does not support it (such as hugetlbfs without huge page alignment).
    fn punch(&self, window: *mut u8, offset: usize, len: usize) {
        match self {
            Self::File { file, .. } => Region::punch(file, offset, len),
            Self::Anonymous => Region::remove(window.wrapping_add(offset), len),
        }
    }
}

/// 64-bit FNV-1a for type keys.
#[cfg(crossheap)]
struct Fnv(u64);

#[cfg(crossheap)]
impl Fnv {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    /// Two different starting points, combined into 128 bits
    const SEEDS: [u64; 2] = [0xcbf2_9ce4_8422_2325, 0x6c62_272e_07bb_0142];

    fn write(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(Self::PRIME);
        }
    }

    /// The pointer map and type key of type `T`.
    fn of<T: Shared>() -> (EdgeMap, [u64; 2]) {
        let mut map = EdgeMap::default();
        T::edges(&mut map, 0);
        let key = Self::key(type_name::<T>(), size_of::<T>(), map.as_slice());
        (map, key)
    }

    /// Type name + size + pointer map.
    fn key(name: &str, size: usize, edges: &[u32]) -> [u64; 2] {
        Self::SEEDS.map(|seed| {
            let mut h = Self(seed);
            h.write(name.as_bytes());
            h.write(&size.to_le_bytes());
            for e in edges {
                h.write(&e.to_le_bytes());
            }
            h.0
        })
    }
}

/// This process's side of a public heap: where the window is, how to extend the file, the collector thread pool, the type number cache.
#[cfg(crossheap)]
pub struct Inner {
    /// The region: the window lies inside it, and the Arc makes it outlive the heap
    space: Arc<Space>,
    index: usize,
    window: NonNull<u8>,
    layout: WindowLayout,
    backing: Backing,
    pool: Pool,
    /// Types seen by this process: (address of the type name, type number)
    types: SegVec<(usize, u32)>,
    /// An allocation buffer reused by scope
    spare: AtomicPtr<Tlab>,
    /// This handle's slot in the attachment table
    slot: usize,
    /// When the handle was created: `checked` counts from here
    born: std::time::Instant,
    /// When the owner was last confirmed alive (nanoseconds since `born`)
    checked: AtomicU64,
}

// SAFETY: the state in the window is all atomics or protected by the handshake; the rest is thread safe
#[cfg(crossheap)]
unsafe impl Send for Inner {}
// SAFETY: as above
#[cfg(crossheap)]
unsafe impl Sync for Inner {}

#[cfg(crossheap)]
impl Inner {
    /// Window `index` is already mapped onto `backing`; with `fresh` write a new superblock, otherwise check it. On error, drop gives the window back.
    pub fn new(space: Arc<Space>, index: usize, backing: Backing, threads: NonZeroUsize, fresh: bool) -> io::Result<Self> {
        let window = NonNull::new(space.region().window(index)).expect("the window address is non-null");
        let mut me = Self { space, index, window, layout: WindowLayout::new(), backing, pool: Pool::new(threads), types: SegVec::default(), spare: AtomicPtr::new(null_mut()), slot: ATTACH_CAP, born: std::time::Instant::now(), checked: AtomicU64::new(0) };
        if fresh {
            me.backing.commit(0, PAGE);
            // SAFETY: a new heap; the first page of the window just got memory and nobody reads it yet
            let incarnation = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), (index, Process::current().pid));
            // SAFETY: as above
            unsafe { me.window.as_ptr().cast::<Super>().write(Super::new(index as u64, incarnation, Process::current())) };
        } else if me.sup().heap.load(Ordering::Acquire) != index as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "the heap number in the superblock does not match the window"));
        }
        me.slot = me.attach().ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "this public heap's attachment table is full"))?;
        Ok(me)
    }

    /// Take a slot in the attachment table to register this process; when full, clean up dead attachments and try again.
    fn attach(&self) -> Option<usize> {
        let me = Process::current();
        let claim = || (0..ATTACH_CAP).find(|&i| self.attachment(i).pid.compare_exchange(0, me.pid, Ordering::AcqRel, Ordering::Relaxed).is_ok());
        let slot = claim().or_else(|| {
            self.reap_dead();
            claim()
        })?;
        let a = self.attachment(slot);
        a.inside.store(0, Ordering::Relaxed);
        a.waiting.store(0, Ordering::Relaxed);
        a.start.store(me.start, Ordering::Release);
        Some(slot)
    }

    fn attachment(&self, i: usize) -> &Attachment {
        // SAFETY: the attachment table is in the superblock page (with memory since creation), i < ATTACH_CAP; its entries are all atomics
        unsafe { &*self.at::<Attachment>(ATTACH_OFF).add(i) }
    }

    /// The process of attachment slot `i` is alive (free slots and ones being cleaned up count as not alive).
    fn alive(&self, i: usize) -> bool {
        let a = self.attachment(i);
        let pid = a.pid.load(Ordering::Acquire);
        pid != 0 && pid != REAPING && Process { pid, start: a.start.load(Ordering::Acquire) }.alive()
    }

    /// Clean up every dead attachment.
    ///
    /// The one holding the collection request is left alone: if its slot went to a new process everyone would think the collector is alive and wait forever; it is cleaned up after the collector taking over replaces it.
    fn reap_dead(&self) {
        let owner = self.sup().request.load(Ordering::SeqCst) as usize;
        for i in 0..ATTACH_CAP {
            let pid = self.attachment(i).pid.load(Ordering::Acquire);
            if pid != 0 && pid != REAPING && i + 1 != owner && !self.alive(i) {
                self.reap(i, pid);
            }
        }
    }

    /// Clean up dead attachment `i` (pid `pid`): return the entries it holds, clear its scope count and free the slot. The pid is first swapped for [`REAPING`]; only the one that succeeds does the work.
    fn reap(&self, i: usize, pid: u32) {
        let a = self.attachment(i);
        if a.pid.compare_exchange(pid, REAPING, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return;
        }
        let holder = u32::try_from(i + 1).expect("attachment slot");
        // Return every entry it holds (including ones half claimed, with the pointer not yet written)
        for j in 0..self.sup().entries.load(Ordering::Acquire) {
            if self.entry(j).holder.load(Ordering::Acquire) == holder {
                self.release_entry(j);
            }
        }
        a.inside.store(0, Ordering::Release);
        a.waiting.store(0, Ordering::Release);
        a.start.store(0, Ordering::Relaxed);
        a.pid.store(0, Ordering::Release);
    }

    /// Before claiming a collection: let mutators held at the door by the previous collection in first (waking takes time, and without giving way they would starve under back-to-back collections).
    /// Dead attachments are not waited for; at most [`YIELD_ROUNDS`] rounds.
    fn yield_to_waiting(&self) {
        for _ in 0..YIELD_ROUNDS {
            let Some(i) = (0..ATTACH_CAP).find(|&i| self.attachment(i).waiting.load(Ordering::SeqCst) != 0 && self.alive(i)) else {
                return;
            };
            let waiting = &self.attachment(i).waiting;
            waiting.wait(waiting.load(Ordering::SeqCst), POLL);
        }
    }

    /// Claim the collection: take it if nobody is collecting; wait while someone alive is collecting; take over if they died (killed in the middle of collecting).
    /// `done_by_other`: return false right away once someone else finished (for single collections: no need to collect again right after someone did); otherwise wait until it is ours.
    fn claim_collection(&self, done_by_other: bool) -> bool {
        let sup = self.sup();
        let me = u32::try_from(self.slot + 1).expect("attachment slot");
        loop {
            let owner = sup.request.load(Ordering::SeqCst);
            if owner == 0 {
                self.yield_to_waiting();
                if sup.request.compare_exchange(0, me, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                    return true;
                }
            } else if self.alive(owner as usize - 1) {
                sup.request.wait(owner, POLL);
                if done_by_other && sup.request.load(Ordering::SeqCst) != owner {
                    return false;
                }
            } else if sup.request.compare_exchange(owner, me, Ordering::SeqCst, Ordering::SeqCst).is_ok() {
                sup.takeovers.fetch_add(1, Ordering::Relaxed);
                return true;
            }
        }
    }

    /// Wait until every attachment's scope is empty (not waiting for dead ones), at most [`PATIENCE`]; true once empty.
    fn drain(&self) -> bool {
        let start = std::time::Instant::now();
        for i in 0..ATTACH_CAP {
            let inside = &self.attachment(i).inside;
            loop {
                let n = inside.load(Ordering::SeqCst);
                if n == 0 || !self.alive(i) {
                    break;
                }
                if start.elapsed() >= PATIENCE {
                    return false;
                }
                inside.wait(n, POLL);
            }
        }
        true
    }

    /// Give up the collection claim and wake those waiting at the door.
    fn release(&self) {
        let sup = self.sup();
        sup.request.store(0, Ordering::SeqCst);
        sup.request.wake_all();
    }

    /// Stop-the-world collection: claim it (returning if someone just collected), wait for scope to empty (giving up and retrying if it does not), clean up dead attachments, mark + sweep.
    /// Marking writes only a new epoch and the epoch is published last, and sweeping starts only after marking is done, so redoing it from scratch after the collector is killed is safe.
    fn collect(&self) {
        self.collect_with(false);
    }

    /// As [`Inner::collect`]; with `shrink`, every empty block found by sweeping goes back to the system, none kept.
    /// For heaps collected only by their owner ([`crate::Heap::attach_cross_heap`]) this does nothing while the owner lives: the roots in the owner's private heap are not visible here.
    fn collect_with(&self, shrink: bool) {
        if self.sup().owner_only.load(Ordering::Acquire) != 0 && self.is_alive() {
            return;
        }
        self.collect_rooted(&[], shrink, None);
    }

    /// Become the owner: nothing to do for a heap this process created; a persisted heap whose owner is gone is taken over (a new owner continuing after a restart).
    /// Taking over collects it from its own entries (whatever only the old owner's private heap held dies), returns handle entries still pointing at the old owner's private objects,
    /// and clears every slot pointing outside the region: those were the old owner's private addresses, meaningless here. Then this process is recorded as the owner.
    fn take_over(&self) -> io::Result<()> {
        let sup = self.sup();
        let me = Process::current();
        let owner = Process { pid: sup.owner_pid.load(Ordering::Acquire), start: sup.owner_start.load(Ordering::Acquire) };
        if owner.pid == me.pid {
            return Ok(());
        }
        if sup.persist.load(Ordering::Acquire) == 0 || !self.is_alive() {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only a cross-heap created by this process, or a persisted one whose owner is gone, can be attached"));
        }
        if owner.alive() {
            return Err(io::Error::new(io::ErrorKind::ResourceBusy, "the cross-heap's owner is still running"));
        }
        let mut retry = Retry::new();
        while !(self.claim_collection(false) && self.drain()) {
            self.release();
            retry.pause();
        }
        self.reap_dead();
        sup.owner_only.store(0, Ordering::Release);
        let private = Injector::new();
        Self::collect_members(&[self], &[], false, Some(&private));
        for slot in crate::Heap::drain(&private) {
            // SAFETY: a pointer slot (one AtomicU64 first) of a live object of this heap, found by the marking that just finished; nobody else is inside
            unsafe { &*core::ptr::with_exposed_provenance::<AtomicU64>(slot) }.store(0, Ordering::Release);
        }
        sup.owner_start.store(me.start, Ordering::Release);
        sup.owner_pid.store(me.pid, Ordering::Release);
        self.release();
        Ok(())
    }

    /// Collection by the owner (the private heap it is attached to): `extra` holds data addresses of this heap's objects traced from the private heap, also roots. Returns this round's epoch
    /// and, when it collected, the slots (addresses) of live objects pointing at private objects.
    pub fn collect_owned(&self, extra: &[usize], shrink: bool) -> (u32, Option<Vec<usize>>) {
        let private = Injector::new();
        let collected = self.collect_rooted(extra, shrink, Some(&private));
        (self.sup().epoch.load(Ordering::Acquire), collected.then(|| crate::Heap::drain(&private)))
    }

    /// `data` (the data address of an object of this heap) survived the collection of epoch `epoch`.
    pub fn survived(data: *mut u8, epoch: u32) -> bool {
        // SAFETY: an object of this heap not yet overwritten by a new allocation (the caller asks right after the collection, with no mutators)
        unsafe { &*PHeader::of(data) }.core.is_marked(epoch)
    }

    /// Returns false when someone else just collected.
    fn collect_rooted(&self, extra: &[usize], shrink: bool, private: Option<&Injector<usize>>) -> bool {
        let mut retry = Retry::new();
        loop {
            if !self.claim_collection(true) {
                return false;
            }
            if self.drain() {
                break;
            }
            self.release();
            retry.pause();
        }
        self.reap_dead();
        Self::collect_members(&[self], extra, shrink, private);
        self.release();
        true
    }

    /// Collect several heaps together: claim each heap's collection in increasing heap number and start only when all are empty; if one cannot be waited for, give everything up and retry (so group collections never deadlock each other).
    ///
    /// One at a time: claim heap k's request and wait for it to empty before claiming heap k+1. So as long as mutators nest by increasing heap number
    /// ([`CrossHeap::scope_with`]), a thread in a lower heap waiting to enter a higher one does not block it: the higher heap is not held yet. Only reverse nesting waits on each other,
    /// and then everything is given up and retried after backing off.
    fn collect_group(members: &[&Self]) {
        let mut retry = Retry::new();
        'retry: loop {
            for (k, m) in members.iter().enumerate() {
                m.claim_collection(false);
                if !m.drain() {
                    for held in members[..=k].iter().rev() {
                        held.release();
                    }
                    retry.pause();
                    continue 'retry;
                }
            }
            break;
        }
        for m in members {
            m.reap_dead();
        }
        Self::collect_members(members, &[], false, None);
        for m in members.iter().rev() {
            m.release();
        }
    }

    pub fn index(&self) -> usize {
        self.index
    }

    /// Which heap (window) a public offset falls in.
    pub fn heap_of(off: u64) -> Option<usize> {
        usize::try_from(off).ok().map(|o| o / WINDOW).filter(|&k| k < WINDOWS)
    }

    /// Heap identity (see [`Super::incarnation`]).
    pub fn incarnation(&self) -> u64 {
        self.sup().incarnation.load(Ordering::Acquire)
    }

    /// The heap file's path (anonymous heaps have none).
    fn path(&self) -> Option<&std::path::Path> {
        match &self.backing {
            Backing::File { path, .. } => path.as_deref(),
            Backing::Anonymous => None,
        }
    }

    /// The holder word this heap uses when registering in `target` as the holder: with [`SAME_DIR`] when in the same directory.
    pub fn holder_word(&self, target: &Self) -> u32 {
        let same_dir = self.path().zip(target.path()).is_some_and(|(a, b)| Registry::of(a).dir() == Registry::of(b).dir());
        HEAP_HOLDER | if same_dir { SAME_DIR } else { 0 } | u32::try_from(self.index).expect("heap number")
    }

    /// The heap is alive: never marked dead, and the owner is still there (or it is persisted, or anonymous). On finding the owner gone, mark it dead and delete the heap file and marker.
    pub fn is_alive(&self) -> bool {
        let sup = self.sup();
        if sup.dead.load(Ordering::Acquire) != 0 {
            return false;
        }
        if matches!(self.backing, Backing::Anonymous) {
            return true;
        }
        let owner = Process { pid: sup.owner_pid.load(Ordering::Acquire), start: sup.owner_start.load(Ordering::Acquire) };
        if sup.persist.load(Ordering::Acquire) != 0 || owner.alive() {
            return true;
        }
        sup.dead.store(1, Ordering::Release);
        if let Some(path) = self.path() {
            Registry::of(path).bury(path, self.index, self.incarnation());
        }
        false
    }

    /// As [`Inner::is_alive`], but within [`ALIVE_RECHECK`] of the last confirmation only the "dead" flag is checked (reading /proc is not cheap).
    fn alive_cached(&self) -> bool {
        if self.sup().dead.load(Ordering::Acquire) != 0 {
            return false;
        }
        let now = u64::try_from(self.born.elapsed().as_nanos()).unwrap_or(u64::MAX);
        let last = self.checked.load(Ordering::Relaxed);
        if u128::from(now.saturating_sub(last)) < ALIVE_RECHECK.as_nanos() {
            return true;
        }
        let alive = self.is_alive();
        if alive {
            self.checked.store(now, Ordering::Relaxed);
        }
        alive
    }

    /// Whether the holder word + identity is one of the heaps in the group (registrations held by heaps of the group are decided by tracing in a group collection).
    fn held_by(members: &[&Self], holder: u32, incarnation: u64) -> bool {
        holder & HEAP_HOLDER != 0 && members.iter().any(|m| m.index == (holder & HOLDER_INDEX) as usize && m.incarnation() == incarnation)
    }

    /// Before collecting: return registrations whose holder is another heap in the same directory that has died (or whose number changed owner). Uncertain ones stay.
    fn release_dead_holders(&self) {
        let Some(path) = self.path() else { return };
        let registry = Registry::of(path);
        let mut verdicts: Vec<((usize, u64), Liveness)> = Vec::new();
        for i in 0..self.sup().entries.load(Ordering::Acquire) {
            let e = self.entry(i);
            let holder = e.holder.load(Ordering::Acquire);
            if e.ptr.load(Ordering::Acquire) == 0 || holder & (HEAP_HOLDER | SAME_DIR) != HEAP_HOLDER | SAME_DIR {
                continue;
            }
            let key = ((holder & HOLDER_INDEX) as usize, e.holder_incarnation.load(Ordering::Acquire));
            let verdict = if let Some(&(_, v)) = verdicts.iter().find(|(k, _)| *k == key) {
                v
            } else {
                let v = registry.liveness(key.0, Some(key.1));
                verdicts.push((key, v));
                v
            };
            if matches!(verdict, Liveness::Dead | Liveness::Gone) {
                self.release_entry(i);
            }
        }
    }

    pub fn sup(&self) -> &Super {
        // SAFETY: the first page of the window exists since creation and holds the superblock (all atomics)
        unsafe { &*self.window.as_ptr().cast() }
    }

    fn at<T>(&self, offset: usize) -> *mut T {
        self.window.as_ptr().wrapping_add(offset).cast()
    }

    /// The address of a public offset in this process.
    pub fn ptr(&self, off: u64) -> *mut u8 {
        self.space.region().base().as_ptr().wrapping_add(usize::try_from(off).expect("public offset"))
    }

    /// The public offset of an absolute address in this process, when it lies in the public region.
    pub fn offset_of(&self, addr: usize) -> Option<u64> {
        let base = self.space.region().base().as_ptr().addr();
        addr.checked_sub(base).filter(|&o| o < REGION && o != 0).map(|o| o as u64)
    }

    /// The public offset falls within this heap's window.
    pub fn owns(&self, off: u64) -> bool {
        usize::try_from(off).is_ok_and(|o| o / WINDOW == self.index)
    }

    /// Make a part cover at least up to window offset `end`.
    fn commit(&self, segment: Segment, end: usize) {
        let committed = &self.sup().committed[segment.index()];
        let have = usize::try_from(committed.load(Ordering::Acquire)).expect("offset within the window");
        if have >= end {
            return;
        }
        let (start, limit) = self.layout.segment(segment);
        let to = end.next_multiple_of(PAGE).min(limit);
        let from = have.max(start);
        // Nothing used in this part yet (for example a collection with no entries): nothing to extend (fallocate rejects length 0)
        if to <= from {
            return;
        }
        self.backing.commit(from, to - from);
        committed.fetch_max(to as u64, Ordering::AcqRel);
    }

    fn type_entry(&self, ty: u32) -> &TypeEntry {
        // SAFETY: the index comes from the type table cursor, and its page was extended; entries are all atomics
        unsafe { &*self.at::<TypeEntry>(self.layout.types).add(ty as usize) }
    }

    /// The pointer map of type `ty`.
    pub fn edges(&self, ty: u32) -> &[u32] {
        let e = self.type_entry(ty);
        let (map, n) = (e.map.load(Ordering::Relaxed) as usize, e.edges.load(Ordering::Relaxed) as usize);
        // SAFETY: ready is set only after the pointer map is written, and readers (collections after objects of this type were allocated) come after it
        unsafe { core::slice::from_raw_parts(self.at::<u32>(self.layout.map).add(map), n) }
    }

    pub fn has_edges(&self, ty: u32) -> bool {
        self.type_entry(ty).edges.load(Ordering::Relaxed) != 0
    }

    /// The type number: the last one in the buffer first, then this process's cache, finally look it up in (or register it in) the type table.
    pub fn type_of<T: Shared>(&self, tlab: &Tlab) -> u32 {
        let tag = type_name::<T>().as_ptr().addr();
        if let Some((t, ty)) = tlab.last.get()
            && t == tag
        {
            return ty;
        }
        let ty = self.types.iter().find(|(t, _)| *t == tag).map_or_else(
            || {
                let ty = self.register::<T>();
                self.types.push((tag, ty));
                ty
            },
            |&(_, ty)| ty,
        );
        tlab.last.set(Some((tag, ty)));
        ty
    }

    /// Look the type up in the type table (another thread / process may have registered it), registering it if missing: the pointer map goes into the pointer map area and the entry is marked ready last.
    /// Two threads registering the same type at once get two numbers with identical pointer maps, which is harmless.
    fn register<T: Shared>(&self) -> u32 {
        let (map, key) = Fnv::of::<T>();
        let sup = self.sup();
        let known = (sup.types.load(Ordering::Acquire) as usize).min(TYPE_CAP);
        if let Some(ty) = (0..u32::try_from(known).expect("type table capacity")).find(|&ty| self.type_entry(ty).has_key(key)) {
            return ty;
        }
        let ty = sup.types.fetch_add(1, Ordering::AcqRel);
        assert!((ty as usize) < TYPE_CAP, "the public heap's type table is full");
        let edges = map.as_slice();
        let n = u32::try_from(edges.len()).expect("pointer slot count");
        let start = sup.map.fetch_add(n, Ordering::AcqRel);
        assert!((start + n) as usize <= MAP_CAP, "the public heap's pointer maps are full");
        self.commit(Segment::Types, self.layout.types + (ty as usize + 1) * size_of::<TypeEntry>());
        self.commit(Segment::Map, self.layout.map + (start + n) as usize * size_of::<u32>());
        // SAFETY: [start, start + n) is the part of the pointer map area this thread just took, with memory
        unsafe { self.at::<u32>(self.layout.map).add(start as usize).copy_from_nonoverlapping(edges.as_ptr(), edges.len()) };
        let e = self.type_entry(ty);
        e.edges.store(n, Ordering::Relaxed);
        e.map.store(start, Ordering::Relaxed);
        e.size.store(u32::try_from(size_of::<T>()).expect("objects are at most 4 GiB"), Ordering::Relaxed);
        for (k, v) in e.key.iter().zip(key) {
            k.store(v, Ordering::Relaxed);
        }
        e.ready.store(1, Ordering::Release);
        ty
    }

    /// Whether `ty` in the type table is `T` (comparing type keys: type name + size + pointer map).
    fn same_type<T: Shared>(&self, ty: u32) -> bool {
        let (_, key) = Fnv::of::<T>();
        self.type_entry(ty).has_key(key)
    }

    fn entry(&self, i: u32) -> &Entry {
        // SAFETY: the index comes from the entry table cursor (or the returned stack), and its page was extended; entries are all atomics
        unsafe { &*self.at::<Entry>(self.layout.entries).add(i as usize) }
    }

    /// Take a handle entry (see [`HANDLE_HOLDER`]) holding `header` (an absolute header address, private or of this heap); returns its address, the handle's identity.
    pub fn claim_handle_entry(&self, header: usize) -> *const Entry {
        let i = self.claim_entry_for(header as u64, HANDLE_HOLDER, 0);
        self.entry(i)
    }

    /// The data address of the object a handle entry of this heap points at when it lives in this heap; 0 otherwise (an empty or foreign entry, or a handle object still private).
    pub fn handle_target(&self, entry: u64) -> usize {
        let table = self.at::<Entry>(self.layout.entries).addr();
        let Some(i) = usize::try_from(entry).ok().and_then(|e| e.checked_sub(table)).filter(|d| d % size_of::<Entry>() == 0).map(|d| d / size_of::<Entry>()) else { return 0 };
        if i >= self.sup().entries.load(Ordering::Acquire) as usize {
            return 0;
        }
        let e = self.entry(u32::try_from(i).expect("entry index"));
        if e.holder.load(Ordering::Acquire) != HANDLE_HOLDER {
            return 0;
        }
        let data = Self::handle_data(e);
        if self.offset_of(data).is_some_and(|off| self.owns(off)) { data } else { 0 }
    }

    /// The data address a handle entry points at.
    fn handle_data(e: &Entry) -> usize {
        let header = usize::try_from(e.ptr.load(Ordering::Acquire)).unwrap_or(0);
        crate::layout::Header::data(core::ptr::with_exposed_provenance(header)).addr()
    }

    /// After marking with `epoch`: return handle entries whose object of this heap died, and (unless the owner lives and collects this heap) entries still pointing at a private object.
    fn reap_handles(&self, epoch: u32) {
        let owner_lives = self.sup().owner_only.load(Ordering::Acquire) != 0 && self.is_alive();
        for i in 0..self.sup().entries.load(Ordering::Acquire) {
            let e = self.entry(i);
            if e.holder.load(Ordering::Acquire) != HANDLE_HOLDER {
                continue;
            }
            let data = Self::handle_data(e);
            let dead = match self.offset_of(data).filter(|&off| self.owns(off)) {
                Some(_) => !Self::survived(core::ptr::with_exposed_provenance_mut(data), epoch),
                None => !owner_lives,
            };
            if dead {
                self.release_entry(i);
            }
        }
    }

    /// Take an entry for public offset `off`, held by this attachment (only inside one of this heap's scopes).
    pub fn claim_entry(&self, off: u64) -> u32 {
        self.claim_entry_for(off, u32::try_from(self.slot + 1).expect("attachment slot"), 0)
    }

    /// As [`Inner::claim_entry`], held by `holder` (another public heap: [`Inner::holder_word`], with `incarnation` its identity).
    pub fn claim_entry_for(&self, off: u64, holder: u32, incarnation: u64) -> u32 {
        let sup = self.sup();
        let i = Stack::on(&sup.free_entries).pop(|i| &self.entry(i).next).unwrap_or_else(|| {
            let i = sup.entries.fetch_add(1, Ordering::AcqRel);
            assert!((i as usize) < self.layout.entry_cap, "the public heap's entry table is full");
            self.commit(Segment::Entries, self.layout.entries + (i as usize + 1) * size_of::<Entry>());
            i
        });
        let e = self.entry(i);
        e.holder.store(holder, Ordering::Relaxed);
        e.holder_incarnation.store(incarnation, Ordering::Relaxed);
        e.ptr.store(off, Ordering::Release);
        i
    }

    /// The entry is owned by nobody (holder 0): cleaning up dead processes and rebuilding registrations in group collections leave it alone.
    pub fn disown_entry(&self, i: u32) {
        self.entry(i).holder.store(0, Ordering::Release);
    }

    /// A handle is dropped: clear the entry and put it back on the stack (at any time, on any thread).
    pub fn release_entry(&self, i: u32) {
        let e = self.entry(i);
        // Clear the holder first: cleanup of dead processes finds unreturned entries by holder, and an entry already returned must not be returned twice
        e.holder.store(0, Ordering::Release);
        e.ptr.store(0, Ordering::Release);
        Stack::on(&self.sup().free_entries).push(i, &e.next);
    }

    fn state(&self, i: u32) -> &BlockState {
        // SAFETY: the index comes from the block cursor, and its page was extended; entries are all atomics
        unsafe { &*self.at::<BlockState>(self.layout.states).add(i as usize) }
    }

    fn block(&self, i: u32) -> Block {
        // SAFETY: block i of the block area, opened (with memory), block aligned (the window is window aligned and the block area starts block aligned)
        unsafe { Block::at(self.at(self.layout.blocks + i as usize * BLOCK)) }
    }

    /// Open `n` consecutive new blocks at the block cursor (extending the file) and return the first index.
    fn open_blocks(&self, n: usize) -> u32 {
        let count = u32::try_from(n).expect("block count");
        let i = self.sup().blocks.fetch_add(count, Ordering::AcqRel);
        assert!(i as usize + n <= self.layout.max_blocks, "the public heap's window is used up");
        self.commit(Segment::States, self.layout.states + (i as usize + n) * size_of::<BlockState>());
        self.backing.commit(self.layout.blocks + i as usize * BLOCK, n * BLOCK);
        i
    }

    /// Take a block for an allocation buffer: a swept one from the available stack first, otherwise open a new block.
    fn acquire(&self) -> Block {
        let sup = self.sup();
        sup.allocated.fetch_add(BLOCK as u64, Ordering::Relaxed);
        let i = Stack::on(&sup.available).pop(|i| &self.state(i).next).unwrap_or_else(|| {
            let i = self.open_blocks(1);
            self.state(i).kind.store(Kind::Small as u32, Ordering::Release);
            i
        });
        let b = self.block(i);
        b.reused();
        b
    }

    /// Large objects: open a run of new blocks, with the object header at the start of the first one.
    /// Large objects: open a run of new blocks, with the object header at the start of the first one; returns (address, first block index, block count). The blocks' kind is registered once the object is written
    /// ([`Inner::publish_large`]): if the process dies in between, the blocks stay "never opened" and sweeping does not read a half-written header.
    fn alloc_large(&self, bytes: usize) -> (*mut u8, u32, u32) {
        let n = bytes.div_ceil(BLOCK);
        let i = self.open_blocks(n);
        self.sup().allocated.fetch_add((n * BLOCK) as u64, Ordering::Relaxed);
        (self.block(i).line(0), i, u32::try_from(n).expect("block count"))
    }

    /// The large object is written: register the blocks' kind, tail first and head last (sweeping recognizes a large object from its head).
    fn publish_large(&self, first: u32, n: u32) {
        for j in first + 1..first + n {
            self.state(j).kind.store(Kind::LargeTail as u32, Ordering::Release);
        }
        self.state(first).kind.store(Kind::LargeHead as u32, Ordering::Release);
    }

    /// Collect (the handshake already holds back the mutators of every heap in `members`): mark in parallel from the entry tables, then sweep each heap in parallel.
    ///
    /// The epoch is the larger of "last completed" and "last started" + 1: if the previous collection was killed half way, objects it marked must not count as marked this time.
    /// Other processes may die in the middle of opening blocks / taking entries (cursor advanced, file not yet extended): first extend those two tables up to their cursors so scanning never touches pages without memory.
    ///
    /// For several heaps together: entries whose holder is a heap of the group are not roots (tracing decides), and after marking these registrations are rebuilt from the cross-heap edges traced — new ones registered first,
    /// old ones returned after, so being killed in between leaves only extras (a single collection taking over still treats them as roots).
    /// `extra`: additional roots for a single collection (data addresses of objects in the first heap, traced by the owner's private heap).
    /// `private`: slots (addresses) of live objects pointing outside the region (at private heap objects) are reported here.
    fn collect_members(members: &[&Self], extra: &[usize], shrink: bool, private: Option<&Injector<usize>>) {
        let in_group = |e: &Entry| members.len() > 1 && Self::held_by(members, e.holder.load(Ordering::Acquire), e.holder_incarnation.load(Ordering::Acquire));
        let mut epochs = Vec::with_capacity(members.len());
        let mut roots = Vec::new();
        let mut blocks = 0;
        for (m, heap) in members.iter().enumerate() {
            let sup = heap.sup();
            let last = sup.epoch.load(Ordering::Acquire).max(sup.marking.load(Ordering::Acquire));
            let epoch = last.checked_add(1).filter(|&e| e <= MAX_EPOCH).expect("out of epochs");
            sup.marking.store(epoch, Ordering::Release);
            epochs.push(epoch);
            let n = sup.blocks.load(Ordering::Acquire) as usize;
            blocks += n;
            heap.commit(Segment::States, heap.layout.states + n * size_of::<BlockState>());
            heap.commit(Segment::Entries, heap.layout.entries + sup.entries.load(Ordering::Acquire) as usize * size_of::<Entry>());
            heap.release_dead_holders();
            for i in 0..sup.entries.load(Ordering::Acquire) {
                let e = heap.entry(i);
                let off = e.ptr.load(Ordering::Acquire);
                if off != 0 && !in_group(e) && e.holder.load(Ordering::Acquire) != HANDLE_HOLDER {
                    roots.push((m, PHeader::of(heap.ptr(off)).expose_provenance()));
                }
            }
        }
        roots.extend(extra.iter().map(|&data| (0, PHeader::of(core::ptr::with_exposed_provenance(data)).expose_provenance())));
        let marked: Vec<Member<'_>> = members.iter().zip(&epochs).map(|(&heap, &epoch)| Member { heap, epoch }).collect();
        let found = Injector::new();
        let grey = Injector::new();
        let team = members[0].pool.team(blocks);
        Marker::new(&marked, (members.len() > 1).then_some(&found), &grey, team.len()).reporting_private(private).run(&team, &roots);
        drop(team);
        if members.len() > 1 {
            Self::reregister(members, &found);
        }
        for (heap, epoch) in members.iter().zip(epochs) {
            heap.reap_handles(epoch);
            heap.sweep_all(epoch, shrink);
        }
    }

    /// After a group collection marks: the cross-heap registrations inside the group are replaced by the ones traced this time (one per (source heap, target) pair). New ones first, old ones returned after.
    fn reregister(members: &[&Self], found: &Injector<(usize, u64)>) {
        let old: Vec<Vec<u32>> = members
            .iter()
            .map(|heap| {
                (0..heap.sup().entries.load(Ordering::Acquire))
                    .filter(|&i| {
                        let e = heap.entry(i);
                        e.ptr.load(Ordering::Acquire) != 0 && Self::held_by(members, e.holder.load(Ordering::Acquire), e.holder_incarnation.load(Ordering::Acquire))
                    })
                    .collect()
            })
            .collect();
        let mut edges = Vec::new();
        loop {
            match found.steal() {
                Steal::Success(e) => edges.push(e),
                Steal::Retry => {}
                Steal::Empty => break,
            }
        }
        edges.sort_unstable();
        edges.dedup();
        for (source, off) in edges {
            let target = members.iter().find(|m| m.owns(off)).expect("every edge found points into a heap of the group");
            target.claim_entry_for(off, members[source].holder_word(target), members[source].incarnation());
        }
        for (heap, old) in members.iter().zip(old) {
            for i in old {
                heap.release_entry(i);
            }
        }
    }

    /// Sweep (marking with `epoch` is done): empty the available stack, reclassify every block and publish the epoch.
    fn sweep_all(&self, epoch: u32, shrink: bool) {
        let sup = self.sup();
        let spare = if shrink { 0 } else { (usize::try_from(sup.allocated.load(Ordering::Relaxed)).unwrap_or(usize::MAX) / BLOCK).max(MIN_SPARE_BLOCKS) };
        let blocks = sup.blocks.load(Ordering::Acquire) as usize;
        // Empty the available stack; blocks with free lines are pushed again by sweeping
        sup.available.store(0, Ordering::Release);
        let cursor = AtomicUsize::new(0);
        let swept = self.pool.team(blocks).run(|_| self.sweep_some(&cursor, blocks, epoch));
        let (mut live, mut empty) = (0, Vec::new());
        for (bytes, dead, emptied) in swept {
            live += bytes;
            empty.extend(emptied);
            // Dead large objects are taken apart only after every block is swept: their blocks become small-object blocks, and workers still sweeping must not sweep them again as small blocks
            for head in dead {
                self.free_large(head, &mut empty);
            }
        }
        empty.sort_unstable();
        self.punch_blocks(empty.get(spare..).unwrap_or_default());
        sup.live.store(live as u64, Ordering::Relaxed);
        sup.allocated.store(0, Ordering::Relaxed);
        sup.collections.fetch_add(1, Ordering::AcqRel);
        sup.epoch.store(epoch, Ordering::Release);
    }

    /// Sweep batches of blocks taken in turn; returns live bytes, dead large objects (first block index) and small-object blocks swept empty.
    fn sweep_some(&self, cursor: &AtomicUsize, blocks: usize, epoch: u32) -> (usize, Vec<u32>, Vec<u32>) {
        let (mut live, mut dead, mut empty) = (0, Vec::new(), Vec::new());
        loop {
            let start = cursor.fetch_add(SWEEP_BATCH, Ordering::AcqRel);
            if start >= blocks {
                return (live, dead, empty);
            }
            for i in start..(start + SWEEP_BATCH).min(blocks) {
                let i = u32::try_from(i).expect("block index");
                match Kind::from(self.state(i).kind.load(Ordering::Acquire)) {
                    Kind::Small => {
                        // SAFETY: marking is done and there are no mutators; the block holds public heap objects
                        let (state, bytes, _) = unsafe { self.block(i).sweep::<PHeader>(epoch, &Panics::default(), None) };
                        live += bytes;
                        if matches!(state, State::Empty) {
                            empty.push(i);
                        }
                        if !matches!(state, State::Full) {
                            Stack::on(&self.sup().available).push(i, &self.state(i).next);
                        }
                    }
                    Kind::LargeHead => {
                        // SAFETY: a large object's header is at the start of its first block
                        let h = unsafe { &*self.block(i).line(0).cast::<Core>() };
                        if h.is_marked(epoch) {
                            live += h.bytes();
                        } else {
                            dead.push(i);
                        }
                    }
                    Kind::LargeTail | Kind::Unused => {}
                }
            }
        }
    }

    /// Take apart a dead large object: zero the metadata of its blocks, turn them into small-object blocks and push them on the available stack. Tail blocks first, the head last:
    /// if the process is killed half way the head remains, and the next collection takes it apart again, skipping blocks already done (no longer LargeTail), so nothing is pushed twice.
    fn free_large(&self, head: u32, empty: &mut Vec<u32>) {
        // SAFETY: a large object's header is at the start of its first block, not yet taken apart
        let n = unsafe { &*self.block(head).line(0).cast::<Core>() }.bytes().div_ceil(BLOCK);
        let tails = head + 1..head + u32::try_from(n).expect("block count");
        for j in tails.filter(|&j| Kind::from(self.state(j).kind.load(Ordering::Acquire)) == Kind::LargeTail).chain([head]) {
            let b = self.block(j);
            // SAFETY: the object is dead (no destructor) and the block holds no other objects
            unsafe { b.reset() };
            b.reused();
            self.state(j).kind.store(Kind::Small as u32, Ordering::Release);
            Stack::on(&self.sup().available).push(j, &self.state(j).next);
            empty.push(j);
        }
    }

    /// Give empty blocks (indexes sorted) back to the system: one hole per run of adjacent blocks. The block metadata is zeroed too, and all zeros is exactly a valid empty block (as [`Block::reset`]);
    /// the block state table is not inside the blocks and is unaffected, so they stay on the available stack and fault in zero pages when taken again.
    fn punch_blocks(&self, sorted: &[u32]) {
        for run in sorted.chunk_by(|a, b| a + 1 == *b) {
            let (first, n) = (run[0] as usize, run.len());
            self.backing.punch(self.window.as_ptr(), self.layout.blocks + first * BLOCK, n * BLOCK);
        }
    }

    /// The birth stamp of objects this heap allocates in epoch `epoch`: the heap identity and the epoch mixed together. Two objects occupying the same place one after the other were allocated in different epochs
    /// (a place frees up only after a sweep, and the epoch always grows after a sweep), and a reused heap number has a different identity, so stamps collide only with probability about 2^-[`STAMP_BITS`].
    pub fn stamp(&self, epoch: u32) -> u32 {
        let mut z = self.incarnation() ^ u64::from(epoch).wrapping_mul(SPLITMIX_GAMMA);
        z = (z ^ (z >> SPLITMIX_SHIFTS[0])).wrapping_mul(SPLITMIX_MULS[0]);
        z = (z ^ (z >> SPLITMIX_SHIFTS[1])).wrapping_mul(SPLITMIX_MULS[1]);
        u32::try_from((z ^ (z >> SPLITMIX_SHIFTS[2])) >> u32::BITS).expect("the high 32 bits")
    }

    /// When a weak reference word points at a live object of this heap (an object header at that place and a matching birth stamp), give its data address. Safe even for words sent by other processes:
    /// it reads only table entries and blocks that have memory, and out-of-range offsets, unopened blocks, the middle of an object and the following blocks of a large object are all None.
    /// Call only inside one of this heap's scopes (collections wait for mutators to leave, so the object cannot be collected between the check and its use).
    pub fn locate(&self, word: WeakWord) -> Option<*mut u8> {
        let off = word.offset();
        if off == 0 || !self.owns(off) {
            return None;
        }
        let local = usize::try_from(off).ok()? - self.index * WINDOW;
        let rel = local.checked_sub(self.layout.blocks)?;
        let i = rel / BLOCK;
        let sup = self.sup();
        if i >= sup.blocks.load(Ordering::Acquire) as usize {
            return None;
        }
        let states = usize::try_from(sup.committed[Segment::States.index()].load(Ordering::Acquire)).ok()?;
        if self.layout.states + (i + 1) * size_of::<BlockState>() > states {
            return None;
        }
        let i = u32::try_from(i).ok()?;
        let b = self.block(i);
        let data = self.at::<u8>(local);
        let header = data.wrapping_sub(PHEADER);
        let at_object = match Kind::from(self.state(i).kind.load(Ordering::Acquire)) {
            Kind::Small if header.addr() >= b.line(Block::FIRST_LINE).addr() => {
                let (word, bit) = b.start_bit(header);
                // SAFETY: the start bitmap is in the block's metadata, and the block was opened (it has memory)
                unsafe { &*word }.load(Ordering::Acquire) & bit != 0
            }
            Kind::LargeHead => core::ptr::eq(header, b.line(0)),
            _ => false,
        };
        // SAFETY: checked above that header is a fully written object header
        (at_object && unsafe { (*header.cast::<PHeader>()).stamp } & STAMP_MASK == word.stamp()).then_some(data)
    }

    /// The type of the object at `data` (checked by [`Inner::locate`]) is `T`: first look at this process's cached type number, then compare type keys if it does not match.
    pub fn is_type<T: Shared>(&self, data: *const u8) -> bool {
        // SAFETY: see above
        let ty = unsafe { (*PHeader::of(data)).ty };
        let tag = type_name::<T>().as_ptr().addr();
        self.types.iter().any(|&(t, k)| t == tag && k == ty) || self.same_type::<T>(ty)
    }

    /// The type key of the object at `data`.
    fn key_of(&self, data: *const u8) -> [u64; 2] {
        // SAFETY: data is a live object of this heap, and its type number comes from a registered type
        let ty = unsafe { (*PHeader::of(data)).ty };
        self.type_entry(ty).key.each_ref().map(|k| k.load(Ordering::Relaxed))
    }
}

#[cfg(crossheap)]
impl Drop for Inner {
    fn drop(&mut self) {
        // Every handle is dropped (entries returned) and there are no mutators: free the attachment slot
        if self.slot < ATTACH_CAP {
            let a = self.attachment(self.slot);
            a.start.store(0, Ordering::Relaxed);
            a.pid.store(0, Ordering::Release);
        }
        // The creating handle (the owner) lets go without persist: the heap dies with it — mark it dead (processes still mapping it notice) and delete the file and marker.
        // The superblock must be read and written before unmapping
        if let Backing::File { path: Some(path), owner: true, .. } = &self.backing
            && self.sup().persist.load(Ordering::Acquire) == 0
        {
            self.sup().dead.store(1, Ordering::Release);
            Registry::of(path).bury(path, self.index, self.incarnation());
        }
        // SAFETY: the last reference: no mutators, every handle dropped
        unsafe { self.space.region().unmap(self.index) };
        self.space.release(self.index);
        let spare = *self.spare.get_mut();
        if !spare.is_null() {
            // SAFETY: from Box::into_raw
            drop(unsafe { Box::from_raw(spare) });
        }
    }
}

/// A public heap. Several threads can [`CrossHeap::scope`] at once; when the same heap is also mapped elsewhere (another region, another process), the handshake still excludes them mutually.
#[cfg(crossheap)]
pub struct CrossHeap<'xheap>(Arc<Inner>, PhantomData<Tag<'xheap>>);

#[cfg(crossheap)]
impl From<Inner> for CrossHeap<'_> {
    fn from(inner: Inner) -> Self {
        Self(Arc::new(inner), PhantomData)
    }
}

/// The heap is dead (its owner is gone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg(crossheap)]
pub struct HeapDead;

#[cfg(crossheap)]
impl core::fmt::Display for HeapDead {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("the public heap is dead (the process that created it is gone)")
    }
}

#[cfg(crossheap)]
impl std::error::Error for HeapDead {}

/// Public heap statistics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg(crossheap)]
pub struct CrossHeapStats {
    /// Live bytes after the last collection (including headers)
    pub live: usize,
    /// Bytes newly taken since the last collection
    pub allocated: usize,
    /// Blocks opened
    pub blocks: usize,
    pub collections: u64,
    /// Times a collector was killed (half way through) and someone else took over
    pub takeovers: u64,
}

#[cfg(crossheap)]
impl<'xheap> CrossHeap<'xheap> {
    /// Heap number (= window number).
    pub fn id(&self) -> usize {
        self.0.index
    }

    /// Keep the heap file and heap-number marker when the creating handle is dropped (after the main process exits or restarts, other processes can still [`crate::CrossHeapSpace::open`] it and continue).
    pub fn persist(&self) {
        self.0.sup().persist.store(1, Ordering::Release);
    }

    /// The heap is alive: its owner (the creating process) is still there, or [`CrossHeap::persist`] was called. Once the owner is gone the heap is dead: on finding that, mark it dead and delete the heap file and marker;
    /// this process should then let go of its handles (the mapping goes and memory returns only when the last one is dropped).
    pub fn is_alive(&self) -> bool {
        self.0.is_alive()
    }

    /// Work in this heap and `other` at once (two different public heaps): always enters the lower heap number first. Nesting into several public heaps in this order everywhere,
    /// group collections (holding back and waiting for each heap in heap-number order) never wait on mutators; reverse nesting is not wrong either, only slower as collections give up and retry.
    pub fn scope_with<'other, R>(&self, other: &CrossHeap<'other>, f: impl for<'a, 'b> FnOnce(&CrossHeapScope<'xheap, 'a>, &CrossHeapScope<'other, 'b>) -> R) -> R {
        assert!(self.id() != other.id(), "two different public heaps");
        if self.id() < other.id() { self.scope(|ma| other.scope(|mb| f(ma, mb))) } else { other.scope(|mb| self.scope(|ma| f(ma, mb))) }
    }

    /// As [`CrossHeap::scope`], but does not enter a dead heap (owner gone) and returns [`HeapDead`]. Use it for heaps created by other processes.
    pub fn try_scope<R>(&self, f: impl for<'life> FnOnce(&CrossHeapScope<'xheap, 'life>) -> R) -> Result<R, HeapDead> {
        if !self.0.alive_cached() {
            return Err(HeapDead);
        }
        Ok(self.scope(f))
    }

    /// Slots taken in the attachment table (places mapping this heap: processes, or several regions in one process; including dead ones not yet cleaned up).
    pub fn attached(&self) -> usize {
        (0..ATTACH_CAP).filter(|&i| self.0.attachment(i).pid.load(Ordering::Acquire) != 0).count()
    }

    /// Work on the heap; can be called on several threads at once. Objects allocated in the closure survive the next collection only if they hang from a [`CrossHeapGlobal`] (directly or indirectly).
    pub fn scope<R>(&self, f: impl for<'life> FnOnce(&CrossHeapScope<'xheap, 'life>) -> R) -> R {
        let spare = self.0.spare.swap(null_mut(), Ordering::AcqRel);
        let mut tlab = if spare.is_null() {
            Box::default()
        } else {
            // SAFETY: spare only ever holds Tlabs from Box::into_raw, and after the swap it is ours alone
            unsafe { Box::from_raw(spare) }
        };
        let r = {
            let _gate = Gate::enter(&self.0);
            tlab.adopt((Arc::as_ptr(&self.0).addr(), self.0.sup().collections.load(Ordering::Acquire)));
            // Collection happens only with no mutators, so the epoch does not change within one scope
            let epoch = self.0.sup().epoch.load(Ordering::Acquire);
            f(&CrossHeapScope { heap: &self.0, tlab: &tlab, epoch, stamp: self.0.stamp(epoch), _brand: PhantomData })
        };
        let tlab = Box::into_raw(tlab);
        if self.0.spare.compare_exchange(null_mut(), tlab, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            // SAFETY: it was not put back, so it is still ours alone
            drop(unsafe { Box::from_raw(tlab) });
        }
        r
    }

    /// Stop-the-world collection: set the request, wait until every place attached to this heap (including other processes) has left scope, then mark in parallel + sweep in parallel.
    /// If someone else is collecting, wait for them to finish and return; take over if the collector was killed. Dead processes are not waited for, and the entries they hold are returned here.
    /// Do not call it inside one of this heap's scopes (it would wait forever for itself to leave).
    pub fn collect(&self) {
        self.0.collect();
    }

    /// As [`CrossHeap::collect`], and every empty block found by sweeping goes back to the system (ordinary collections keep some spares according to the allocation since the last one).
    /// Allocating into returned blocks later faults the pages in again.
    pub fn shrink(&self) {
        self.0.collect_with(true);
    }

    /// The heap file's descriptor (anonymous heaps have none): pass it to another process through `SCM_RIGHTS`, and the receiver opens it with [`crate::CrossHeapSpace::open_fd`]
    /// without needing access to the heap file's path.
    pub fn fd(&self) -> Option<std::os::fd::BorrowedFd<'_>> {
        use std::os::fd::AsFd;
        match &self.0.backing {
            Backing::File { file, .. } => Some(file.as_fd()),
            Backing::Anonymous => None,
        }
    }

    /// Mail received so far (see [`CrossHeapScope::post`]).
    pub fn mail(&self) -> u32 {
        self.0.sup().mail.load(Ordering::SeqCst)
    }

    /// Sleep while the mail count is still `seen`, at most `timeout` (waking does not guarantee new mail; check [`CrossHeap::mail`] again).
    /// Do not wait inside one of this heap's scopes (collections would wait forever for you to leave).
    pub fn wait_mail(&self, seen: u32, timeout: Duration) {
        self.0.sup().mail.wait(seen, timeout);
    }

    /// Collect several public heaps (all mapped in this process) together, reclaiming cycles across heaps: [`crate::CrossHeapRef`] registrations held by heaps of the group are not roots,
    /// tracing decides their liveness; after marking, the cross-heap registrations inside the group are replaced by the ones traced. The same heap must not appear twice.
    pub fn collect_group(heaps: &[&CrossHeap<'_>]) {
        // Dead heaps do not take part: the registrations they hold are returned by each heap's collection according to liveness. Heaps collected only by their owner (attached to a private heap as old generation) do not take part either
        let mut members: Vec<&Inner> = heaps.iter().map(|h| &*h.0).filter(|m| m.is_alive() && m.sup().owner_only.load(Ordering::Acquire) == 0).collect();
        members.sort_by_key(|m| m.index);
        assert!(members.windows(2).all(|w| w[0].index != w[1].index), "the same public heap must not appear twice in a group");
        if !members.is_empty() {
            Inner::collect_group(&members);
        }
    }

    /// Heap identity (chosen at random at creation; heap numbers are reused, identities are not).
    pub fn incarnation(&self) -> u64 {
        self.0.incarnation()
    }

    pub fn stats(&self) -> CrossHeapStats {
        let sup = self.0.sup();
        CrossHeapStats {
            live: usize::try_from(sup.live.load(Ordering::Relaxed)).unwrap_or(usize::MAX),
            allocated: usize::try_from(sup.allocated.load(Ordering::Relaxed)).unwrap_or(usize::MAX),
            blocks: sup.blocks.load(Ordering::Relaxed) as usize,
            collections: sup.collections.load(Ordering::Relaxed),
            takeovers: sup.takeovers.load(Ordering::Relaxed),
        }
    }
}

/// One collector worker's promoter in a young collection: copies shareable young objects into the owner's cross-heap (with its own allocation buffer, so workers do not interfere).
/// The collector is the cross-heap's owner and only the owner collects it, so the cross-heap is not collected while copying.
#[cfg(crossheap)]
pub struct Promoter<'h> {
    heap: &'h Inner,
    tlab: Tlab,
    /// The cross-heap's last completed epoch (to judge free lines) and the birth stamp of this batch of objects
    epoch: u32,
    stamp: u32,
}

#[cfg(crossheap)]
impl<'h> Promoter<'h> {
    pub fn new(heap: &'h Inner) -> Self {
        let mut tlab = Tlab::default();
        tlab.adopt((core::ptr::from_ref(heap).addr(), heap.sup().collections.load(Ordering::Acquire)));
        let epoch = heap.sup().epoch.load(Ordering::Acquire);
        Self { heap, tlab, epoch, stamp: heap.stamp(epoch) }
    }

    /// The number of `T` in the cross-heap's type table (registered if missing).
    pub fn type_of<T: Shared>(&self) -> u32 {
        self.heap.type_of::<T>(&self.tlab)
    }

    /// Copy the data of private heap object `from` into the cross-heap (type number `ty`) and return the new data address.
    /// SAFETY (caller): `from` is a live object this thread claimed, and the type number is its own answer.
    pub unsafe fn copy(&self, from: *const Header, ty: u32) -> *mut u8 {
        // SAFETY: see above
        let data = unsafe { &*from }.bytes() - HEADER;
        let bytes = (PHEADER + data).next_multiple_of(GRANULE);
        let large = bytes > LARGE;
        let bytes = if large { Core::large_bytes(bytes) } else { bytes };
        let (p, run) = if large {
            let (p, first, n) = self.heap.alloc_large(bytes);
            (p, Some((first, n)))
        } else {
            (self.tlab.bump(bytes, self.epoch, || self.heap.acquire(), |_| self.heap.acquire()), None)
        };
        // SAFETY: p is new memory of bytes bytes, granule aligned; the data is copied bytewise (shareable types have no destructor and their edges are absolute addresses)
        unsafe {
            p.cast::<PHeader>().write(PHeader::new(bytes, large, ty, self.stamp));
            PHeader::data(p.cast()).copy_from_nonoverlapping(Header::data(from), data);
        }
        match run {
            Some((first, n)) => self.heap.publish_large(first, n),
            None => Block::containing(p).set_start(p),
        }
        PHeader::data(p.cast())
    }
}

/// Operations for this crate only: the trait lives in a private module and is not exported, so it is unreachable outside the crate.
#[cfg(crossheap)]
pub trait CrossHeapInternal {
    fn is(&self, inner: &Arc<Inner>) -> bool;
}

#[cfg(crossheap)]
impl CrossHeapInternal for CrossHeap<'_> {
    fn is(&self, inner: &Arc<Inner>) -> bool {
        Arc::ptr_eq(&self.0, inner)
    }
}

/// Inside scope: increment this attachment's count on the way in and decrement on the way out (also on panic).
///
/// Entering increments the count before checking the collection request, and a collector sets the request before checking the counts (all SeqCst): at least one side sees the other, so no
/// mutator slips in during a collection. Seeing a request, back out and wait; if the collector died (the request stays set), take over and finish the collection.
#[cfg(crossheap)]
struct Gate<'h> {
    inside: &'h AtomicU32,
    request: &'h AtomicU32,
}

#[cfg(crossheap)]
impl<'h> Gate<'h> {
    fn enter(heap: &'h Inner) -> Self {
        let request = &heap.sup().request;
        let a = heap.attachment(heap.slot);
        let (inside, waiting) = (&a.inside, &a.waiting);
        // Record it while held at the door and cancel it once inside (see Attachment::waiting)
        let mut queued = false;
        let leave_queue = |queued: &mut bool| {
            if core::mem::take(queued) && waiting.fetch_sub(1, Ordering::SeqCst) == 1 {
                waiting.wake_all();
            }
        };
        loop {
            let owner = request.load(Ordering::SeqCst);
            if owner != 0 {
                if heap.alive(owner as usize - 1) {
                    if !queued {
                        waiting.fetch_add(1, Ordering::SeqCst);
                        queued = true;
                    }
                    request.wait(owner, POLL);
                } else {
                    // The collector died: take over (cancel the queueing first, since the collector waits for those queued)
                    leave_queue(&mut queued);
                    heap.collect();
                }
                continue;
            }
            inside.fetch_add(1, Ordering::SeqCst);
            if request.load(Ordering::SeqCst) == 0 {
                leave_queue(&mut queued);
                return Self { inside, request };
            }
            inside.fetch_sub(1, Ordering::SeqCst);
            inside.wake_all();
        }
    }
}

#[cfg(crossheap)]
impl Drop for Gate<'_> {
    fn drop(&mut self) {
        self.inside.fetch_sub(1, Ordering::SeqCst);
        if self.request.load(Ordering::SeqCst) != 0 {
            self.inside.wake_all();
        }
    }
}

/// The allocator and brand of one public heap scope; used only on the calling thread.
#[cfg(crossheap)]
pub struct CrossHeapScope<'xheap, 'life> {
    heap: &'life Arc<Inner>,
    tlab: &'life Tlab,
    /// The last completed epoch (to judge free lines)
    epoch: u32,
    /// The birth stamp of objects allocated in this scope ([`Inner::stamp`])
    stamp: u32,
    _brand: PhantomData<(Invariant<'life>, Tag<'xheap>)>,
}

#[cfg(crossheap)]
impl<'xheap> CrossHeapScope<'xheap, '_> {
    /// Allocate an object. The type must not have a destructor (checked at compile time).
    pub fn alloc<'s, T: Shared>(&'s self, value: T) -> CrossHeapLocal<'xheap, 's, T> {
        const {
            assert!(!core::mem::needs_drop::<T>(), "public heap objects must not have destructors");
            assert!(align_of::<T>() <= GRANULE, "object data alignment must not exceed 8 bytes");
            assert!(PHEADER + size_of::<T>() <= MAX_OBJECT, "the object fits one header");
        };
        let bytes = (PHEADER + size_of::<T>()).next_multiple_of(GRANULE);
        let ty = self.heap.type_of::<T>(self.tlab);
        let large = bytes > LARGE;
        let bytes = if large { Core::large_bytes(bytes) } else { bytes };
        let (p, run) = if large {
            let (p, first, n) = self.heap.alloc_large(bytes);
            (p, Some((first, n)))
        } else {
            (self.alloc_small(bytes), None)
        };
        // SAFETY: p is new memory of bytes bytes, granule aligned, owned by this allocation
        let gc = unsafe {
            p.cast::<PHeader>().write(PHeader::new(bytes, large, ty, self.stamp));
            let data = PHeader::data(p.cast());
            data.cast::<T>().write(value);
            CrossHeapLocal::from_data(data)
        };
        // Register only after writing (the start bit of a small object, the block kind of a large one): if the process dies in between, sweeping never reads a half-written object
        match run {
            Some((first, n)) => self.heap.publish_large(first, n),
            None => Block::containing(p).set_start(p),
        }
        gc
    }

    /// Make a handle (entry) for an object.
    pub fn global<'s, B: CrossHeapBrand>(&'s self, gc: CrossHeapLocal<'xheap, 's, B::Of<'xheap, 's>>) -> CrossHeapGlobal<'xheap, B> {
        let entry = self.heap.claim_entry(gc.offset());
        // SAFETY: a ScopeLocal's data pointer is non-null
        CrossHeapGlobal::new(self.heap.clone(), entry, unsafe { NonNull::new_unchecked(gc.as_ptr().cast_mut().cast()) })
    }

    /// Get a new handle to the object of an entry number ([`CrossHeapGlobal::index`], possibly from another mapping or process). None when the entry is empty
    /// or the object's type (type name + size + pointer map) does not match `B`.
    pub fn find<B: CrossHeapBrand>(&self, index: u32) -> Option<CrossHeapGlobal<'xheap, B>> {
        let sup = self.heap.sup();
        if index >= sup.entries.load(Ordering::Acquire) {
            return None;
        }
        let e = self.heap.entry(index);
        let off = e.ptr.load(Ordering::Acquire);
        if off == 0 || e.holder.load(Ordering::Acquire) == HANDLE_HOLDER || !self.heap.owns(off) {
            return None;
        }
        // Inside scope: a non-empty entry ⇒ the object is a root right now and does not die before the next collection; take our own entry below before leaving
        let data = self.heap.ptr(off);
        // SAFETY: the entry points at a live object of this heap
        let ty = unsafe { (*PHeader::of(data)).ty };
        if !self.heap.same_type::<B::Of<'xheap, '_>>(ty) {
            return None;
        }
        let entry = self.heap.claim_entry(off);
        Some(CrossHeapGlobal::new(self.heap.clone(), entry, NonNull::new(data).expect("the object address is non-null")))
    }

    /// Return an entry owned by nobody (left by [`CrossHeapGlobal::persist`]); an empty entry or one still held by a process / heap is left alone and false returned.
    pub fn release(&self, index: u32) -> bool {
        let heap = self.heap;
        if index >= heap.sup().entries.load(Ordering::Acquire) {
            return false;
        }
        let e = heap.entry(index);
        if e.ptr.load(Ordering::Acquire) == 0 || e.holder.load(Ordering::Acquire) != 0 {
            return false;
        }
        heap.release_entry(index);
        true
    }

    /// Turn a private heap [`ScopeLocal`] pointing at an object of this heap (promoted by a young collection, see [`Heap::attach_cross_heap`]) into an object of this heap, to sign it or put it into
    /// this heap's slots; None if it does not point into this heap or the type is not `B`.
    pub fn adopt<'s, B: CrossHeapBrand, T>(&'s self, gc: ScopeLocal<'_, '_, T>) -> Option<CrossHeapLocal<'xheap, 's, B::Of<'xheap, 's>>> {
        let off = self.heap.offset_of(gc.as_ptr().addr()).filter(|&off| self.heap.owns(off))?;
        let data = self.heap.ptr(off);
        // SAFETY: an object of this heap (promoted here) with a matching type; it is not collected within this scope
        self.heap.is_type::<B::Of<'xheap, 's>>(data).then(|| unsafe { CrossHeapLocal::from_data(data) })
    }

    /// The signature of the object a private heap [`ScopeLocal`] points at, when it is an object of this heap (promoted here, see [`Heap::attach_cross_heap`]); None otherwise.
    /// Needs no brand: the type key is read from the object's header.
    pub fn sign_promoted<T>(&self, gc: ScopeLocal<'_, '_, T>) -> Option<Signature> {
        let off = self.heap.offset_of(gc.as_ptr().addr()).filter(|&off| self.heap.owns(off))?;
        let data = self.heap.ptr(off);
        // SAFETY: a live ScopeLocal pointing into this heap is the data of a promoted object, with its header in front
        let stamp = unsafe { (*PHeader::of(data)).stamp };
        Some((WeakWord::from((off, stamp)), self.heap.incarnation(), self.heap.key_of(data)).into())
    }

    /// The object's signature: send it to another process, which opens this heap and finds the object with it ([`CrossHeapScope::resolve`]). A signature keeps nothing alive.
    pub fn sign<T: Shared>(&self, gc: CrossHeapLocal<'xheap, '_, T>) -> Signature {
        (WeakWord::from(gc), self.heap.incarnation(), self.heap.key_of(gc.as_ptr().cast())).into()
    }

    /// The signature points at a live object of this heap with a matching type key (no Rust type needed; signatures may come from untrusted parties and checking only reads).
    pub fn verify(&self, sig: &Signature) -> bool {
        self.find_signed(sig).is_some()
    }

    /// Get an object by signature: when the signature points at a live object of this heap whose type is `B`, give it; otherwise None (the object was collected, the heap number changed owner, the type is wrong, or it is forged).
    /// The result is valid only within this scope; to keep it, hang it from a [`CrossHeapGlobal`] or write it into another object.
    pub fn resolve<'s, B: CrossHeapBrand>(&'s self, sig: &Signature) -> Option<CrossHeapLocal<'xheap, 's, B::Of<'xheap, 's>>> {
        let data = self.find_signed(sig)?;
        // SAFETY: find_signed checked a live object of this heap right now; it is not collected within this scope
        self.heap.is_type::<B::Of<'xheap, 's>>(data).then(|| unsafe { CrossHeapLocal::from_data(data) })
    }

    fn find_signed(&self, sig: &Signature) -> Option<*mut u8> {
        if sig.incarnation() != self.heap.incarnation() {
            return None;
        }
        self.heap.locate(sig.into()).filter(|&data| self.heap.key_of(data) == sig.key())
    }

    /// Post an object to this heap's mailbox for the heap's owner to handle (other processes asking the owner to act for them): take an entry owned by no process pointing at it (so the letter stays even if the poster exits or is killed),
    /// push it into the mailbox and wake the owner waiting for mail. Returns the entry number. The owner takes it with [`CrossHeapScope::take_mail`] and, when done,
    /// returns the entry with [`CrossHeapScope::release`].
    pub fn post<T: Shared>(&self, gc: CrossHeapLocal<'xheap, '_, T>) -> u32 {
        let i = self.heap.claim_entry_for(gc.offset(), 0, 0);
        let sup = self.heap.sup();
        Stack::on(&sup.mailbox).push(i, &self.heap.entry(i).next);
        sup.mail.fetch_add(1, Ordering::SeqCst);
        sup.mail.wake_all();
        i
    }

    /// Take all mail from the mailbox (entry numbers, earliest post first). Get the objects by type with [`CrossHeapScope::find`] and [`CrossHeapScope::release`] them when done.
    pub fn take_mail(&self) -> Vec<u32> {
        Stack::on(&self.heap.sup().mailbox).take_all(|i| &self.heap.entry(i).next)
    }

    fn alloc_small(&self, bytes: usize) -> *mut u8 {
        self.tlab.bump(bytes, self.epoch, || self.heap.acquire(), |_| self.heap.acquire())
    }
}

/// Operations for this crate only: the trait lives in a private module and is not exported, so it is unreachable outside the crate.
#[cfg(crossheap)]
pub trait CrossHeapScopeInternal {
    fn is(&self, inner: &Arc<Inner>) -> bool;

    /// The address of a public offset in this process.
    fn at(&self, off: u64) -> *mut u8;

    /// Heap number.
    fn index(&self) -> usize;

    /// Register an entry in this heap for a reference held by heap `holder`.
    fn register(&self, off: u64, holder: &CrossHeapScope<'_, '_>);

    /// Heap identity.
    fn incarnation(&self) -> u64;

    /// See [`Inner::locate`].
    fn locate(&self, word: WeakWord) -> Option<*mut u8>;

    /// See [`Inner::is_type`].
    fn is_type<T: Shared>(&self, data: *const u8) -> bool;
}

#[cfg(crossheap)]
impl CrossHeapScopeInternal for CrossHeapScope<'_, '_> {
    fn is(&self, inner: &Arc<Inner>) -> bool {
        Arc::ptr_eq(self.heap, inner)
    }

    fn at(&self, off: u64) -> *mut u8 {
        self.heap.ptr(off)
    }

    fn index(&self) -> usize {
        self.heap.index
    }

    fn register(&self, off: u64, holder: &CrossHeapScope<'_, '_>) {
        self.heap.claim_entry_for(off, holder.heap.holder_word(self.heap), holder.heap.incarnation());
    }

    fn incarnation(&self) -> u64 {
        self.heap.incarnation()
    }

    fn locate(&self, word: WeakWord) -> Option<*mut u8> {
        self.heap.locate(word)
    }

    fn is_type<T: Shared>(&self, data: *const u8) -> bool {
        self.heap.is_type::<T>(data)
    }
}

#[cfg(test)]
#[path = "../tests/unit/heap.rs"]
mod tests;
