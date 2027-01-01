//! Marking and tracing: [`Trace`] / [`Tracer`], the work-stealing marking workers [`Crew`], marking [`Marking`] and evacuation copying [`Copier`].
//!
//! [`Trace`]: an object tells the collector what it references; [`Tracer`]: the collector's side, marking and handing new objects to the work queue.
//!
//! Parallel marking: each worker has a crossbeam deque (popping its own LIFO); roots and old values recorded by the write barrier go to the heap's shared grey queue;
//! when its own queue is empty a worker steals in batches (`steal_batch_and_pop`, taking half of another queue at once).
//!
//! During concurrent marking mutators keep running and the write barrier keeps adding to the grey queue: when everyone is idle this round stops, and the rest is drained in one more round when the collection finishes (with the heap held exclusively).
//!
//! Termination: a worker whose own queue is empty and that cannot steal increments the idle count, then keeps stealing with backoff; when the idle count equals the number of workers,
//! all queues are empty and nobody is still tracing (tracing workers are not counted idle), so marking is done. A worker that steals something decrements first and then works;
//! if someone sees "all idle" and exits before the decrement, the stolen work is still finished by the thief, so the result is unaffected.
//!
//! During evacuation each collector thread has a copy buffer: it bump-allocates in the holes of target blocks and copies each moved object whole;
//! the new copy is marked with this round (including line marks and start bits). Target blocks come first from the "can move into" queue (non-candidate blocks unused since sweeping), otherwise new blocks are opened.
use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::num::{NonZeroI8, NonZeroI16, NonZeroI32, NonZeroI64, NonZeroIsize, NonZeroU8, NonZeroU16, NonZeroU32, NonZeroU64, NonZeroUsize};
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicI8, AtomicI16, AtomicI32, AtomicI64, AtomicIsize, AtomicU8, AtomicU16, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
#[cfg(feature = "std")]
use std::collections::HashMap;

use crossbeam_utils::{Backoff, CachePadded};

use crate::bump::Bump;
use crate::handle::{RawSlot, RootTable};
use crate::layout::{Block, Claim, Header, SOLO_BUDGET};
use crate::pages::Pages;
use crate::queue::{Injector, Steal, Stealer, Worker};
use crate::sync::{PerWorker, SegVec, Team};
use crate::types::{Description, Types};
use crate::{Handle, HandleSlot, ScopeLocal, Slot, WordSlot};

/// A type that can live in the heap. Generate it with `#[derive(Trace)]`; do not write it by hand.
///
/// - `Send + Sync`: objects may be read on any thread and traced and finalized by collector threads
/// - types with `ScopeLocal` fields must not implement `Drop` (finalization order is unspecified, so `Drop` could touch an already finalized object); the derive checks this
///
/// # Safety
/// `trace` must call [`Tracer::edge`] once for every directly held `ScopeLocal` / `Slot` (or call `trace` on the field); a missed one is a dangling pointer;
/// `relocate` likewise calls [`Tracer::relocate`] once per edge (or `relocate` on the field), and the collector rewrites moved objects to their new address.
/// `NO_EDGES` may be true only when the type really holds no `ScopeLocal`, and `SELF_CONTAINED` only when it is as described there.
///
/// Neither may panic. A heap that is marked when one does is left half marked, and can only be dropped after that: collecting it or opening a scope panics.
pub unsafe trait Trace: Send + Sync {
    /// The type holds no `ScopeLocal`: the collector need not trace it after marking
    const NO_EDGES: bool = false;
    /// Everything it consists of is in the object itself or behind edges to objects of the same heap: no `Box`, `String` or `Arc`, no address of anything else. Only heaps with nothing but such objects can
    /// be written to a file ([`crate::Heap::dump`]). Data of varying length goes behind the object instead ([`crate::Scope::alloc_tail`]). Then `describe` has to say what the type looks like
    const SELF_CONTAINED: bool = false;

    /// Says what the type looks like and what its edges lead to, for heaps in files. Two types that are laid out differently must not say the same; the name, size and alignment are known already.
    fn describe(_: &mut Description) {}

    fn trace(&self, t: &mut Tracer<'_>);

    /// Replaces `trace` during evacuating collections (heap held exclusively, no mutators): may rewrite edges. Types without edges use the default.
    fn relocate(&mut self, t: &mut Tracer<'_>) {
        let _ = t;
        assert!(Self::NO_EDGES, "types holding ScopeLocal must implement Trace::relocate (use #[derive(Trace)])");
    }
}

/// A table whose entries hold their keys weakly (ephemerons): an entry's value is reachable only while its key is reachable some other way.
///
/// The table's `Trace::trace` / `Trace::relocate` hands each entry's key to [`Tracer::weak_key`] / [`Tracer::weak_key_relocate`] and, when that returns true, the value to
/// [`Tracer::weak_value`] / [`Tracer::weak_value_relocate`]. An entry left pending (false) is resolved later in the same pause: [`Ephemerons::live`] once its key turns out reachable,
/// otherwise [`Ephemerons::dead`].
///
/// # Safety
/// `live` and `dead` touch only the entry given. The table (the `table` pointer passed to `weak_key*`) stays valid and in place from that call until the pause ends,
/// and the entry index keeps naming the same entry (no mutator runs in between: pending entries exist only in stop-the-world pauses).
pub unsafe trait Ephemerons: Send + Sync {
    /// Collector only, in the pause, single-threaded: the key of `entry` was reached after `weak_key*` returned false. Call [`Tracer::weak_key_relocate`] on the key again
    /// (now true: it rewrites the key if it moved and sticks it) and [`Tracer::weak_value_relocate`] on the value.
    fn live(&mut self, entry: u32, t: &mut Tracer<'_>);

    /// Collector only, in the pause, single-threaded: the key of `entry` was not reached; remove the entry. Must not allocate in the heap; the key has not moved.
    fn dead(&mut self, entry: u32);
}

/// A key or value of an ephemeron entry: the data address of the heap object it references, if any.
///
/// # Safety
/// `data` returns the data address of a live object of the heap being collected, or None; `set_data` makes it reference `data` instead
/// (the same object, moved). Objects of other heaps must not be used.
pub unsafe trait WeakEdge {
    fn data(&self) -> Option<NonNull<u8>>;

    /// Called only on keys, with the key's new address after it moved.
    fn set_data(&mut self, data: NonNull<u8>);
}

// SAFETY: a ScopeLocal points at the data of a live object of its heap
unsafe impl<T: Trace> WeakEdge for ScopeLocal<'_, '_, T> {
    fn data(&self) -> Option<NonNull<u8>> {
        NonNull::new(self.as_ptr().cast::<u8>().cast_mut())
    }

    fn set_data(&mut self, data: NonNull<u8>) {
        // SAFETY: the same object, moved (WeakEdge)
        *self = unsafe { ScopeLocal::from_data(data.as_ptr().cast()) };
    }
}

// SAFETY: as for ScopeLocal; None references nothing
unsafe impl<T: Trace> WeakEdge for Option<ScopeLocal<'_, '_, T>> {
    fn data(&self) -> Option<NonNull<u8>> {
        self.as_ref().and_then(WeakEdge::data)
    }

    fn set_data(&mut self, data: NonNull<u8>) {
        if let Some(gc) = self {
            gc.set_data(data);
        }
    }
}

/// How a marking treats ephemeron keys
#[derive(Clone, Copy, PartialEq, Eq)]
enum Ephemeral {
    /// Keys are ordinary edges (concurrent marking; release by count never gets here): conservative, entries never die
    Strong,
    /// Keys are weak: unreached keys leave their entry pending for the fixpoint after the round
    Exact,
}

/// An ephemeron key as the tracer sees it
enum Key {
    /// Not reached yet: the entry is pending (or, releasing by count, nothing to do)
    Pending,
    /// Alive this collection; the new data address when it moved
    Alive(Option<NonNull<u8>>),
}

/// What a trace covers
#[derive(Clone, Copy, PartialEq, Eq)]
enum Reach {
    /// Young objects only (a young collection: old objects are neither moved nor freed)
    Young,
    /// Everything (full and concurrent collections; release by count)
    All,
}

/// The per-type functions of an [`Ephemerons`] table, kept with each pending entry
struct EphemeronFns {
    live: unsafe fn(NonNull<()>, u32, &mut Tracer<'_>),
    dead: unsafe fn(NonNull<()>, u32),
}

/// SAFETY (caller): `table` is the `E` given to `weak_key*`, valid and not otherwise borrowed (see [`Ephemerons`])
unsafe fn ephemeron_live<E: Ephemerons>(table: NonNull<()>, entry: u32, t: &mut Tracer<'_>) {
    // SAFETY: see above
    unsafe { table.cast::<E>().as_mut() }.live(entry, t);
}

/// SAFETY (caller): as [`ephemeron_live`]
unsafe fn ephemeron_dead<E: Ephemerons>(table: NonNull<()>, entry: u32) {
    // SAFETY: see above
    unsafe { table.cast::<E>().as_mut() }.dead(entry);
}

struct FnsOf<E>(PhantomData<E>);

impl<E: Ephemerons> FnsOf<E> {
    const FNS: EphemeronFns = EphemeronFns { live: ephemeron_live::<E>, dead: ephemeron_dead::<E> };
}

/// An entry whose key was not reached when its table was traced
struct Pending {
    table: NonNull<()>,
    entry: u32,
    /// The key's header (unmarked, so not moved, when recorded): marked or forwarded later means reached
    key: *const Header,
    fns: &'static EphemeronFns,
}

// SAFETY: handed between collector threads of one pause; the table and key stay valid until the pause ends (see Ephemerons)
unsafe impl Send for Pending {}

/// What a [`Tracer`] goes by, the same for all workers of a round.
#[derive(Clone, Copy)]
pub struct Round<'t> {
    /// The types of the heap traced
    types: &'t Types,
    epoch: u32,
    /// Counting (promotion / recount): each scanned edge increments its target; the value is the parity of the current count.
    /// Seeds (roots and the remembered set) go straight through visit, uncounted
    count: Option<bool>,
    /// Only one thread changes counts (single-threaded marking): increment with plain reads and writes
    exclusive: bool,
    /// Count logging during concurrent marking: slots rewritten by a mutator between the read and the update of a recount are logged again here (see [`Tracer::raw`])
    log: Option<&'t Injector<usize>>,
    /// How ephemeron keys are treated
    ephemeral: Ephemeral,
    /// What is covered (see [`Tracer::young`])
    reach: Reach,
}

impl<'t> Round<'t> {
    /// Everything reachable, nothing counted.
    pub fn new(types: &'t Types, epoch: u32) -> Self {
        Self { types, epoch, count: None, exclusive: false, log: None, ephemeral: Ephemeral::Strong, reach: Reach::All }
    }
}

/// What a [`Tracer`] does at an edge.
pub enum Mode<'t> {
    /// Marks the target
    Mark,
    /// Marks it, moves it out of a block being evacuated, and rewrites the edge
    Move(&'t mut Copier),
    /// The holder died by reference count: the target (for slots, the one last counted) is handed over for a decrement, and nothing is marked
    Release(&'t mut Vec<usize>),
    /// Notes the target's header; nothing in the heap changes ([`crate::Heap::snapshot`])
    #[cfg_attr(not(feature = "std"), expect(dead_code, reason = "for snapshots, which are there with `std`"))]
    List(&'t mut Vec<*const Header>),
    /// The whole heap is mapped this many bytes further on than when it was written: rewrites the edge, and does not look at the target, whose own turn comes
    #[cfg_attr(any(not(filed), miri), expect(dead_code, reason = "only asked for heaps in files"))]
    Shift(isize),
}

impl<'t> Mode<'t> {
    fn of(copier: Option<&'t mut Copier>) -> Self {
        copier.map_or(Self::Mark, Self::Move)
    }
}

/// A marking worker: marks objects and the lines they span, and pushes objects that need tracing onto its own work queue;
/// during evacuation it also moves objects out of candidate blocks and rewrites edges to the new address.
pub struct Tracer<'t> {
    work: &'t Worker<usize>,
    round: Round<'t>,
    mode: Mode<'t>,
    /// Ephemeron entries whose key was not reached yet (exact mode)
    pending: Vec<Pending>,
}

impl Tracer<'_> {
    /// An edge (read only: concurrent marking, non-evacuating collections).
    pub fn edge<T: Trace>(&mut self, gc: ScopeLocal<'_, '_, T>) {
        if let Mode::Release(decs) = &mut self.mode {
            decs.push(gc.header().expose_provenance());
            return;
        }
        self.visit(gc.header(), T::NO_EDGES);
        self.inc(gc.header());
    }

    /// A rewritable edge (evacuating collections): rewritten to the new address if the object moved.
    pub fn relocate<T: Trace>(&mut self, gc: &mut ScopeLocal<'_, '_, T>) {
        let old = gc.header();
        let new = self.forward(old, T::NO_EDGES);
        if !core::ptr::eq(old, new) {
            // SAFETY: new is the same object, moved, so of the same type
            *gc = unsafe { ScopeLocal::from_data(Header::data(new).cast()) };
        }
        self.inc(new);
    }

    /// This trace belongs to a young collection. In a young collection every old object (one that survived any earlier collection, however many young collections ago)
    /// is neither moved nor freed by this collection, and nothing needs to trace an edge to it: a container may skip the edges it has not added or rewritten since the
    /// previous collection, even if several young collections skipped them before (its new and rewritten edges must still be traced).
    ///
    /// Old objects are still released by reference count, in the background between collections. A skipped edge stays counted from the trace that first counted it
    /// (it is uncounted only when its holder is released by count, which traces everything); a container whose skipped edges move to a new holder object must not let the
    /// old holder uncount them (for example: its trace no longer reports them). Full and concurrent collections trace everything and recount: false there,
    /// and when releasing by count.
    pub fn young(&self) -> bool {
        self.round.reach == Reach::Young
    }

    /// An ephemeron key, from `E::trace` (see [`Ephemerons`]). True: the key is alive this collection (reached already, old in a young collection, not in this heap,
    /// or kept strongly by concurrent marking), and its count is stuck: trace the value now with [`Tracer::weak_value`].
    /// False: the entry is pending, resolved later in this pause through `E::live` / `E::dead` (or, when releasing by count, nothing to do).
    pub fn weak_key<E: Ephemerons, K: WeakEdge>(&mut self, table: NonNull<E>, entry: u32, key: &K) -> bool {
        matches!(self.ephemeron_key::<E>(table, entry, key.data(), false), Key::Alive(_))
    }

    /// As [`Tracer::weak_key`], from `E::relocate` (and `E::live`): on true the key is rewritten to its moved address.
    pub fn weak_key_relocate<E: Ephemerons, K: WeakEdge>(&mut self, table: NonNull<E>, entry: u32, key: &mut K) -> bool {
        match self.ephemeron_key::<E>(table, entry, key.data(), true) {
            Key::Alive(Some(moved)) => {
                key.set_data(moved);
                true
            }
            Key::Alive(None) => true,
            Key::Pending => false,
        }
    }

    /// The value of an entry whose key is alive: its count is stuck, then it is traced as an ordinary edge.
    pub fn weak_value<V: WeakEdge + Trace>(&mut self, value: &V) {
        if matches!(self.mode, Mode::Release(_)) {
            return;
        }
        self.stick_data(value.data());
        value.trace(self);
    }

    /// As [`Tracer::weak_value`], from `E::relocate` (and `E::live`).
    pub fn weak_value_relocate<V: WeakEdge + Trace>(&mut self, value: &mut V) {
        if matches!(self.mode, Mode::Release(_)) {
            return;
        }
        self.stick_data(value.data());
        value.relocate(self);
    }

    /// Stick the count of the object at `data` (when counting: weakly held objects are left to tracing, as release by count could not clear the weak references first).
    /// Young collections do not flip the count parity, so the sticks made at insert ([`crate::Scope::stick`]) and by the last full trace still hold: nothing to do.
    fn stick_data(&self, data: Option<NonNull<u8>>) {
        if self.round.reach == Reach::Young {
            return;
        }
        if let (Some(parity), Some(data)) = (self.round.count, data) {
            let header = Header::of(data.as_ptr());
            // SAFETY: a live object of this heap (WeakEdge)
            unsafe { &*header }.rc_stick_once(parity);
        }
    }

    /// The key of an entry (`relocate`: a moved key's new address is returned).
    fn ephemeron_key<E: Ephemerons>(&mut self, table: NonNull<E>, entry: u32, data: Option<NonNull<u8>>, relocate: bool) -> Key {
        if matches!(self.mode, Mode::Release(_)) {
            return Key::Pending;
        }
        // A table holds its values, not its keys
        if matches!(self.mode, Mode::List(_)) {
            return Key::Alive(None);
        }
        let Some(data) = data else { return Key::Alive(None) };
        if let Mode::Shift(delta) = self.mode {
            return Key::Alive(NonNull::new(data.as_ptr().wrapping_byte_offset(delta)));
        }
        let header = Header::of(data.as_ptr());
        let now = match self.round.ephemeral {
            // An ordinary edge; a read-only trace never moves (no evacuation in those collections, and a key marked in place stays where it is)
            Ephemeral::Strong if relocate => self.forward(header, false),
            Ephemeral::Strong => {
                self.visit(header, false);
                header
            }
            Ephemeral::Exact => {
                let Some(now) = Header::survivor(header, self.round.epoch) else {
                    self.pending.push(Pending { table: table.cast(), entry, key: header, fns: &FnsOf::<E>::FNS });
                    return Key::Pending;
                };
                now
            }
        };
        self.stick_data(NonNull::new(Header::data(now)));
        Key::Alive((relocate && !core::ptr::eq(now, header)).then(|| NonNull::new(Header::data(now)).expect("a moved object has an address")))
    }
}

impl<'t> Tracer<'t> {
    pub(crate) fn new(work: &'t Worker<usize>, round: Round<'t>, mode: Mode<'t>) -> Self {
        Self { work, round, mode, pending: Vec::new() }
    }

    /// Objects are visited through `Trace::relocate` instead of `trace`.
    pub(crate) fn relocating(&self) -> bool {
        matches!(self.mode, Mode::Move(_) | Mode::Shift(_))
    }

    fn inc(&self, header: *const Header) {
        if let Some(parity) = self.round.count {
            // SAFETY: header is a live object
            let h = unsafe { &*header };
            if self.round.exclusive {
                h.rc_inc_exclusive(parity);
            } else {
                h.rc_inc(parity);
            }
        }
    }

    /// A slot ([`Slot`], [`crate::WordSlot`]), read only; `no_edges`: the target has no edges. Normally just an edge; when counting it switches to counting the current value and
    /// increments it; when releasing it hands over the last counted value for a decrement.
    fn raw(&mut self, raw: &RawSlot, no_edges: bool) {
        match &mut self.mode {
            Mode::Release(decs) => {
                decs.extend(raw.counted().map(<*const Header>::expose_provenance));
                return;
            }
            Mode::List(holds) => {
                holds.extend(raw.current());
                return;
            }
            Mode::Mark | Mode::Move(_) | Mode::Shift(_) => {}
        }
        if self.round.count.is_some() {
            let (cur, _) = raw.recount();
            // Concurrent marking: between reading the current value and updating "last counted" a mutator may rewrite the slot; if the slot was not counted yet (a young object's slot),
            // it would not log ⇒ nobody would ever count the new value. If the value changed, log it on its behalf and settle "new +1, counted −1" at the end (logging twice is harmless)
            if let Some(log) = self.round.log
                && raw.current() != cur
                && raw.note(true, || false) != 0
            {
                log.push((&raw const *raw).expose_provenance());
            }
            if let Some(cur) = cur {
                self.visit(cur, no_edges);
                self.inc(cur);
            }
        } else {
            raw.promote();
            if let Some(h) = raw.current() {
                self.visit(h, no_edges);
            }
        }
    }

    /// A slot, rewritable (evacuating collections): rewritten to the new address if moved; when counting, counts the new value and increments it.
    fn raw_mut(&mut self, raw: &RawSlot, no_edges: bool) {
        if let Mode::Shift(delta) = self.mode {
            raw.shift(delta);
            return;
        }
        if let Some(old) = raw.current() {
            let new = self.forward(old, no_edges);
            if !core::ptr::eq(old, new) {
                raw.relocate(new);
            }
        }
        if self.round.count.is_none() {
            raw.promote();
        } else if let (Some(cur), _) = raw.recount() {
            self.inc(cur);
        }
    }

    /// A handle's target: marked (moving if needed; the entry is rewritten after marking), never counted.
    fn handle(&mut self, header: *const Header, no_edges: bool) {
        if !matches!(self.mode, Mode::Release(_)) {
            self.forward(header, no_edges);
        }
    }

    /// Mark an object, moving it if it is in an evacuation candidate block; return its current header.
    fn forward(&mut self, header: *const Header, no_edges: bool) -> *const Header {
        if let Mode::Shift(delta) = self.mode {
            return header.wrapping_byte_offset(delta);
        }
        // SAFETY: header comes from this heap's ScopeLocal / roots, the object is alive
        let h = unsafe { &*header };
        // Objects already marked in place this round are not moved (young objects pointed to directly from old objects are marked in place first during young evacuation)
        if let Mode::Move(copier) = &mut self.mode
            && !h.is_large()
            && Block::containing(header.cast()).is_evacuating()
            && !h.is_marked(self.round.epoch)
        {
            return match h.claim() {
                Claim::Moved(to) => to,
                Claim::Mine => {
                    // SAFETY: this thread claimed it; it lives in a block
                    let to = unsafe { copier.copy(header) };
                    // SAFETY: as above
                    unsafe { Header::forward(header, to) };
                    self.queue(to, no_edges);
                    to
                }
            };
        }
        self.visit(header, no_edges);
        header
    }

    /// Mark an object; push it on the work queue when it is first seen this round and has edges.
    fn visit(&mut self, header: *const Header, no_edges: bool) {
        if let Mode::List(holds) = &mut self.mode {
            holds.push(header);
            return;
        }
        // SAFETY: header comes from this heap's ScopeLocal / roots, the object is alive
        let h = unsafe { &*header };
        if !h.mark(self.round.epoch) {
            return;
        }
        if !h.is_large() {
            Block::containing(header.cast()).mark_lines(header.cast(), h.bytes(), self.round.epoch);
        }
        self.queue(header, no_edges);
    }

    /// An object just marked: its edges are next, unless the slot that led to it is of a type with `NO_EDGES`, which has to be true of the object's own type too.
    fn queue(&self, header: *const Header, no_edges: bool) {
        if !no_edges {
            self.work.push(header.expose_provenance());
            return;
        }
        #[cfg(debug_assertions)]
        {
            // SAFETY: the object is alive and was not moved
            let info = unsafe { &*header }.info(self.round.types);
            assert!(info.no_edges, "a slot of a type with NO_EDGES leads to a {}, which has edges: they would be missed (the slot's type needs a Trace impl that leaves NO_EDGES false)", (info.name)());
        }
    }

    /// Trace (or relocate) one object taken from the work queue.
    fn scan(&mut self, item: usize) {
        let header = core::ptr::with_exposed_provenance::<Header>(item);
        // SAFETY: the queue holds only live objects marked this round; in relocating mode each is taken out by one thread only (exclusive)
        unsafe { Header::visit(header, self.round.types, self) };
    }
}

// SAFETY: a ScopeLocal is itself an edge
unsafe impl<T: Trace> Trace for ScopeLocal<'_, '_, T> {
    const SELF_CONTAINED: bool = true;

    fn describe(d: &mut Description) {
        d.edge::<T>();
    }

    fn trace(&self, t: &mut Tracer<'_>) {
        t.edge(*self);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        t.relocate(self);
    }
}

// SAFETY: the value in the slot is an edge
unsafe impl<T: Trace> Trace for Slot<'_, '_, T> {
    const SELF_CONTAINED: bool = true;

    fn describe(d: &mut Description) {
        d.edge::<T>();
    }

    fn trace(&self, t: &mut Tracer<'_>) {
        t.raw(self.raw_slot(), T::NO_EDGES);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        t.raw_mut(self.raw_slot(), T::NO_EDGES);
    }
}

// SAFETY: the pointer in the word (if any) is an edge; the target type is unknown, so it is treated as having edges
unsafe impl Trace for WordSlot<'_, '_> {
    const SELF_CONTAINED: bool = true;

    fn trace(&self, t: &mut Tracer<'_>) {
        t.raw(self.raw_slot(), false);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        t.raw_mut(self.raw_slot(), false);
    }
}

// SAFETY: the handle's target is an edge; the handle itself never changes
unsafe impl<T: Trace> Trace for Handle<'_, '_, T> {
    const SELF_CONTAINED: bool = true;

    fn describe(d: &mut Description) {
        d.edge::<T>();
    }

    fn trace(&self, t: &mut Tracer<'_>) {
        t.handle(self.header(), T::NO_EDGES);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        if let Mode::Shift(delta) = t.mode {
            self.shift(delta);
        } else {
            self.trace(t);
        }
    }
}

// SAFETY: the handle in the slot (if any) is an edge
unsafe impl<T: Trace> Trace for HandleSlot<'_, '_, T> {
    const SELF_CONTAINED: bool = true;

    fn describe(d: &mut Description) {
        d.edge::<T>();
    }

    fn trace(&self, t: &mut Tracer<'_>) {
        if let Some(h) = self.get() {
            h.trace(t);
        }
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        if let Mode::Shift(delta) = t.mode {
            self.shift(delta);
        } else {
            self.trace(t);
        }
    }
}

/// Types without `ScopeLocal`: nothing to trace.
macro_rules! leaf {
    ($contained:literal: $($ty:ty),* $(,)?) => {$(
        // SAFETY: no ScopeLocal
        unsafe impl Trace for $ty {
            const NO_EDGES: bool = true;
            const SELF_CONTAINED: bool = $contained;
            fn trace(&self, _: &mut Tracer<'_>) {}
        }
    )*};
}

leaf!(false: String, str);

leaf!(
    true:
    (),
    bool,
    char,
    u8,
    u16,
    u32,
    u64,
    u128,
    usize,
    i8,
    i16,
    i32,
    i64,
    i128,
    isize,
    f32,
    f64,
    Duration,
    NonZeroU8,
    NonZeroU16,
    NonZeroU32,
    NonZeroU64,
    NonZeroUsize,
    NonZeroI8,
    NonZeroI16,
    NonZeroI32,
    NonZeroI64,
    NonZeroIsize,
    AtomicBool,
    AtomicU8,
    AtomicU16,
    AtomicU32,
    AtomicU64,
    AtomicUsize,
    AtomicI8,
    AtomicI16,
    AtomicI32,
    AtomicI64,
    AtomicIsize,
);

// SAFETY: no value
unsafe impl<T: ?Sized + Send + Sync> Trace for PhantomData<T> {
    const NO_EDGES: bool = true;
    const SELF_CONTAINED: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

/// Containers traced element by element: `$ty` uses `T` as the element type, `in` ones have the elements in themselves and `out` ones elsewhere, and `$iter` turns `&self` into an iterator over the elements.
macro_rules! each {
    (@in $d:ident) => {
        const SELF_CONTAINED: bool = T::SELF_CONTAINED;
        fn describe($d: &mut Description) {
            $d.field::<T>();
        }
    };
    (@out $d:ident) => {};
    ($($at:tt [$($gen:tt)*] $ty:ty => |$s:ident| $iter:expr, |$m:ident| $iter_mut:expr;)*) => {$(
        // SAFETY: traces every element
        unsafe impl<$($gen)*> Trace for $ty {
            const NO_EDGES: bool = T::NO_EDGES;
            each!(@$at d);
            fn trace(&self, t: &mut Tracer<'_>) {
                if !Self::NO_EDGES {
                    let $s = self;
                    for v in $iter {
                        v.trace(t);
                    }
                }
            }
            fn relocate(&mut self, t: &mut Tracer<'_>) {
                if !Self::NO_EDGES {
                    let $m = self;
                    for v in $iter_mut {
                        v.relocate(t);
                    }
                }
            }
        }
    )*};
}

each! {
    in [T: Trace] Option<T> => |s| s, |m| m;
    out [T: Trace + ?Sized] Box<T> => |s| core::iter::once(&**s), |m| core::iter::once(&mut **m);
    out [T: Trace] [T] => |s| s, |m| m;
    in [T: Trace, const N: usize] [T; N] => |s| s, |m| m;
    out [T: Trace] Vec<T> => |s| s, |m| m;
    out [T: Trace] VecDeque<T> => |s| s, |m| m;
    out [K: Send + Sync, T: Trace] BTreeMap<K, T> => |s| s.values(), |m| m.values_mut();
}

#[cfg(feature = "std")]
each! {
    out [K: Send + Sync, T: Trace, H: Send + Sync] HashMap<K, T, H> => |s| s.values(), |m| m.values_mut();
}

/// Tuples: traced field by field.
macro_rules! tuple {
    ($($name:ident)+) => {
        // SAFETY: traces every field
        unsafe impl<$($name: Trace),+> Trace for ($($name,)+) {
            const NO_EDGES: bool = $($name::NO_EDGES)&&+;
            const SELF_CONTAINED: bool = $($name::SELF_CONTAINED)&&+;
            fn describe(d: &mut Description) {
                $(d.field::<$name>();)+
            }
            #[allow(non_snake_case)]
            fn trace(&self, t: &mut Tracer<'_>) {
                let ($($name,)+) = self;
                $($name.trace(t);)+
            }
            #[allow(non_snake_case)]
            fn relocate(&mut self, t: &mut Tracer<'_>) {
                let ($($name,)+) = self;
                $($name.relocate(t);)+
            }
        }
    };
}

tuple!(A);
tuple!(A B);
tuple!(A B C);
tuple!(A B C D);
tuple!(A B C D E);
tuple!(A B C D E F);

/// A crew of marking workers: each worker id has a local deque (popping its own LIFO); roots and values recorded by the write barrier go to the shared grey queue;
/// when its own queue is empty a worker steals in batches (`steal_batch_and_pop`, taking half of another queue at once).
///
/// Termination: a worker whose own queue is empty and that cannot steal increments the idle count, then keeps stealing with backoff; when the idle count equals the number of workers,
/// all queues are empty and nobody is still tracing (tracing workers are not counted idle), so marking is done. A worker that steals something decrements first and then works;
/// if someone sees "all idle" and exits before the decrement, the stolen work is still finished by the thief, so the result is unaffected.
pub struct Crew<'g> {
    /// One local queue per worker id, taken (once) by that worker's thread
    locals: PerWorker<Worker<usize>>,
    stealers: Vec<Stealer<usize>>,
    /// The shared grey queue
    grey: &'g Injector<usize>,
    idle: CachePadded<AtomicUsize>,
}

impl<'g> Crew<'g> {
    pub fn new(workers: usize, grey: &'g Injector<usize>) -> Self {
        let locals: Vec<Worker<usize>> = (0..workers).map(|_| Worker::new_lifo()).collect();
        let stealers = locals.iter().map(Worker::stealer).collect();
        Self { locals: locals.into_iter().collect(), stealers, grey, idle: CachePadded::new(AtomicUsize::new(0)) }
    }

    pub fn len(&self) -> usize {
        self.locals.len()
    }

    /// The local queue of worker `me` (taken once per id, only on that worker's thread).
    pub fn take(&self, me: usize) -> Worker<usize> {
        // SAFETY: worker id me runs on this one thread only
        unsafe { self.locals.take(me) }.expect("each worker id takes its local queue once")
    }

    /// Give worker `me`'s local queue back (taken by [`Crew::take`]) for that id's next taker. Only before the round that takes it again starts.
    pub fn put(&self, me: usize, local: Worker<usize>) {
        // SAFETY: called on the thread that took it, before the round that takes it again is published (publishing orders this write before the taker)
        unsafe { self.locals.put(me, local) };
    }

    /// Before another round with the same crew (every local queue put back): nobody is idle yet.
    pub fn reset(&self) {
        self.idle.store(0, Ordering::Release);
    }

    /// One worker alone (no other worker of this crew has started): pop its own queue and take from the grey queue, scanning at most `budget` items.
    /// True once both are empty (marking is done), false when the budget runs out with work left (all of it still in `local` or the grey queue).
    pub fn solo(&self, local: &Worker<usize>, budget: usize, mut scan: impl FnMut(usize)) -> bool {
        let mut left = budget;
        loop {
            let item = match local.pop() {
                Some(item) => item,
                None => match self.grey.steal_batch_and_pop(local) {
                    Steal::Success(item) => item,
                    Steal::Empty => return true,
                    Steal::Retry => continue,
                },
            };
            if left == 0 {
                local.push(item);
                return false;
            }
            left -= 1;
            scan(item);
        }
    }

    /// Worker `me` works until every worker is idle: pop its own first, steal when empty, and go idle to wait for the others when there is nothing to steal.
    ///
    /// When `scan` panics (a `Trace` of the user's), this worker counts as idle from then on, so that the others end and the panic is reported.
    pub fn drain(&self, me: usize, local: &Worker<usize>, mut scan: impl FnMut(usize)) {
        struct Gone<'a>(&'a AtomicUsize);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::AcqRel);
            }
        }
        let gone = Gone(&self.idle);
        loop {
            while let Some(item) = local.pop() {
                scan(item);
            }
            if let Some(item) = self.steal(me, local) {
                scan(item);
                continue;
            }
            self.idle.fetch_add(1, Ordering::AcqRel);
            match self.wait(me, local) {
                Some(item) => scan(item),
                None => break,
            }
        }
        // Counted already
        core::mem::forget(gone);
    }

    /// While idle, keep stealing with backoff; returns None once everyone is idle.
    fn wait(&self, me: usize, local: &Worker<usize>) -> Option<usize> {
        let backoff = Backoff::new();
        loop {
            if self.idle.load(Ordering::Acquire) == self.locals.len() {
                return None;
            }
            if let Some(item) = self.steal(me, local) {
                self.idle.fetch_sub(1, Ordering::AcqRel);
                return Some(item);
            }
            backoff.snooze();
        }
    }

    /// Steal from the shared grey queue first, then from the other workers starting with the next one; move a batch into its own queue and return one of them.
    fn steal(&self, me: usize, local: &Worker<usize>) -> Option<usize> {
        let n = self.stealers.len();
        loop {
            let found = core::iter::once(self.grey.steal_batch_and_pop(local)).chain((1..n).map(|k| self.stealers[(me + k) % n].steal_batch_and_pop(local))).collect::<Steal<usize>>();
            match found {
                Steal::Success(item) => return Some(item),
                Steal::Empty => return None,
                Steal::Retry => {}
            }
        }
    }
}

pub struct Marking<'g> {
    crew: Crew<'g>,
    round: Round<'g>,
    /// Evacuating collections: one copy buffer per worker id (none = no evacuation)
    copiers: PerWorker<Copier>,
    /// Evacuating collections: worker 0 first rewrites the root table's slots to the moved addresses (greying the roots at the same time)
    roots: Option<&'g RootTable>,
    /// Young evacuation ([`crate::YoungEvacuation::Full`]): worker 0 rewrites these remembered slots to the moved addresses
    slots: &'g [usize],
    /// Young evacuation: worker 0 moves the objects of these handle entries like roots (the entries themselves are rewritten after marking)
    handles: Option<&'g RootTable<Arc<Pages>>>,
    /// Pending ephemeron entries handed back by each worker id at the end of a round
    pending: PerWorker<Vec<Pending>>,
}

impl<'g> Marking<'g> {
    pub fn new(workers: usize, types: &'g Types, epoch: u32, grey: &'g Injector<usize>) -> Self {
        Self { crew: Crew::new(workers, grey), round: Round::new(types, epoch), copiers: PerWorker::default(), roots: None, slots: &[], handles: None, pending: (0..workers).map(|_| Vec::new()).collect() }
    }

    /// Ephemeron keys are weak (stop-the-world full and young collections): after marking, a fixpoint resolves the entries left pending ([`Marking::run`]).
    /// Otherwise they are ordinary edges.
    pub fn ephemerons(mut self, exact: bool) -> Self {
        self.round.ephemeral = if exact { Ephemeral::Exact } else { Ephemeral::Strong };
        self
    }

    /// A young collection: reported to traced objects by [`Tracer::young`].
    pub fn young(mut self) -> Self {
        self.round.reach = Reach::Young;
        self
    }

    /// Young evacuation: worker 0 rewrites these remembered slots (addresses) to the moved addresses (greying the targets at the same time).
    pub fn relocating_slots(mut self, slots: &'g [usize]) -> Self {
        self.slots = slots;
        self
    }

    /// Young evacuation: every entry of the handle table acts as a root and its object may move.
    pub fn relocating_handles(mut self, handles: &'g RootTable<Arc<Pages>>) -> Self {
        self.handles = Some(handles);
        self
    }

    /// Concurrent marking: the count logging queue.
    pub fn logging(mut self, log: &'g Injector<usize>) -> Self {
        self.round.log = Some(log);
        self
    }

    /// Counting mode (promotion in young collections, recount in stop-the-world full collections).
    pub fn counting(mut self, parity: Option<bool>) -> Self {
        self.round.count = parity;
        self
    }

    /// Evacuating collections: each worker carries a copy buffer; traced objects in candidate blocks move into the blocks in `targets` (opening new blocks registered in `blocks` when short);
    /// worker 0 relocates the roots. `last` is the last completed epoch (to judge free lines).
    pub fn evacuating(mut self, roots: &'g RootTable, targets: &Injector<Block>, blocks: &SegVec<Block>, pages: &Pages, moved: &AtomicUsize, last: u32) -> Self {
        self.copiers = (0..self.crew.len()).map(|_| Copier::new(targets, blocks, pages, moved, last, self.round.epoch)).collect();
        self.roots = Some(roots);
        self
    }

    /// Mark the roots (writing line marks too) and put the ones needing tracing on the grey queue.
    pub fn seed(types: &Types, grey: &Injector<usize>, roots: &[*const Header], epoch: u32) {
        let seed = Worker::new_lifo();
        let mut t = Tracer::new(&seed, Round::new(types, epoch), Mode::Mark);
        for &root in roots {
            t.visit(root, false);
        }
        while let Some(item) = seed.pop() {
            grey.push(item);
        }
    }

    /// Young collections: the objects currently referenced by the remembered slots (addresses) act as roots (young ones are marked and greyed; old ones stop the trace).
    pub fn seed_slots(types: &Types, grey: &Injector<usize>, slots: &[usize], epoch: u32) {
        let seed = Worker::new_lifo();
        let mut t = Tracer::new(&seed, Round::new(types, epoch), Mode::Mark);
        for &slot in slots {
            // SAFETY: the slot lives in the object written to; that object was reachable when written and is not freed before this collection (see Scope::written)
            let slot = unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(slot) };
            if let Some(h) = slot.current() {
                t.visit(h, false);
            }
        }
        while let Some(item) = seed.pop() {
            grey.push(item);
        }
    }

    /// Mark from the grey queue until every worker is idle; then, when ephemeron keys are weak, resolve the pending entries until a pass reaches no new key.
    ///
    /// The calling thread first marks alone (see [`Marking::solo`]); the other workers are woken only if work is left after [`SOLO_BUDGET`] items.
    pub fn run(&self, team: &Team<'_>) {
        self.round(team, false);
        if self.round.ephemeral == Ephemeral::Exact {
            self.fixpoint(team);
        }
    }

    /// One marking round. `again`: a later round of the same collection (the roots were relocated by the first).
    fn round(&self, team: &Team<'_>, again: bool) {
        self.crew.reset();
        let alone = self.crew.len() > 1;
        if alone && self.solo(again) {
            return;
        }
        team.run(|me| self.work(me, alone || again));
    }

    /// Ephemerons after a round: entries whose key got reached are made live (key and value traced on worker 0's queue and copy buffer, as in [`Marking::solo`]) and another
    /// round marks from their values; a pass that reaches no key ends it, and the entries still pending are dead.
    fn fixpoint(&self, team: &Team<'_>) {
        loop {
            let mut pending = Vec::new();
            for me in 0..self.crew.len() {
                // SAFETY: the round is over; the calling thread is the only one left
                pending.extend(unsafe { self.pending.take(me) }.into_iter().flatten());
            }
            if pending.is_empty() {
                return;
            }
            let (live, dead): (Vec<Pending>, Vec<Pending>) = pending.into_iter().partition(|p| Header::survivor(p.key, self.round.epoch).is_some());
            if live.is_empty() {
                for p in dead {
                    // SAFETY: the table of a pending entry is valid until the pause ends, and only this thread touches it now (see Ephemerons)
                    unsafe { (p.fns.dead)(p.table, p.entry) };
                }
                return;
            }
            let local = self.crew.take(0);
            // SAFETY: worker id 0's copy buffer, on the calling thread, between rounds
            let mut copier = unsafe { self.copiers.take(0) };
            let mut left = {
                let mut t = Tracer::new(&local, self.round, Mode::of(copier.as_mut()));
                for p in live {
                    // SAFETY: as above
                    unsafe { (p.fns.live)(p.table, p.entry, &mut t) };
                }
                core::mem::take(&mut t.pending)
            };
            left.extend(dead);
            // SAFETY: as above
            unsafe { self.pending.put(0, left) };
            self.put_back(0, local, copier);
            self.round(team, true);
        }
    }

    /// Give worker `me`'s queue and copy buffer back for the next round. Only on the thread that took them, before that round is published.
    fn put_back(&self, me: usize, local: Worker<usize>, copier: Option<Copier>) {
        self.crew.put(me, local);
        if let Some(copier) = copier {
            // SAFETY: see above
            unsafe { self.copiers.put(me, copier) };
        }
    }

    /// Hand a worker's pending ephemeron entries back (on its own thread, at the end of its round), to those already there: worker 0 has some from marking alone and from the pass before.
    fn hand_back(&self, me: usize, t: &mut Tracer<'_>) {
        if !t.pending.is_empty() {
            // SAFETY: on worker me's thread
            unsafe { self.pending.add(me, &mut t.pending) };
        }
    }

    /// Worker 0 alone on the calling thread: relocate the roots (first round only), then mark until the queues are empty (true: marking is done without waking anyone, which for a
    /// small collection costs more than the marking itself) or [`SOLO_BUDGET`] items were scanned (false: the round that follows continues from worker 0's queue with every worker).
    /// Either way worker 0's queue and copy buffer are put back.
    fn solo(&self, again: bool) -> bool {
        let local = self.crew.take(0);
        // SAFETY: as in work: worker id 0's copy buffer, on the calling thread, before any other worker starts
        let mut copier = unsafe { self.copiers.take(0) };
        let done = {
            // Counting as in the parallel round (atomic increments): the info word is shared with other bits
            let mut t = Tracer::new(&local, self.round, Mode::of(copier.as_mut()));
            if !again {
                self.relocate_roots(&mut t);
            }
            let done = self.crew.solo(&local, SOLO_BUDGET, |item| t.scan(item));
            self.hand_back(0, &mut t);
            done
        };
        self.put_back(0, local, copier);
        done
    }

    /// `rooted`: worker 0 already relocated the roots (in [`Marking::solo`], or in the first round).
    fn work(&self, me: usize, rooted: bool) {
        let local = self.crew.take(me);
        // SAFETY: copy buffers are also taken once per worker id per round, only on that worker's thread
        let mut copier = unsafe { self.copiers.take(me) };
        {
            // With a single worker nobody else changes counts (mutators do not touch counts, and the decrement queue is empty now)
            let round = Round { exclusive: self.crew.len() == 1, ..self.round };
            let mut t = Tracer::new(&local, round, Mode::of(copier.as_mut()));
            if me == 0 && !rooted {
                self.relocate_roots(&mut t);
            }
            self.crew.drain(me, &local, |item| t.scan(item));
            self.hand_back(me, &mut t);
        }
        self.put_back(me, local, copier);
    }

    /// Worker 0's part before marking: forward the roots (and in young evacuation the handle entries and remembered slots) to their moved addresses.
    fn relocate_roots(&self, t: &mut Tracer<'_>) {
        if let Some(roots) = self.roots {
            roots.relocate(|h| t.forward(h, false));
            if let Some(handles) = self.handles {
                for entry in handles.entries() {
                    t.forward(entry, false);
                }
            }
            for &slot in self.slots {
                // SAFETY: the slot lives in the old object written to and is not freed before this collection (see Scope::written); no mutator writes it during the pause
                let slot = unsafe { &*core::ptr::with_exposed_provenance::<RawSlot>(slot) };
                if let Some(old) = slot.current() {
                    let new = t.forward(old, false);
                    if !core::ptr::eq(old, new) {
                        slot.relocate(new);
                    }
                }
            }
        }
    }
}

pub struct Copier {
    /// Blocks that can be moved into (valid only during this collection)
    targets: *const Injector<Block>,
    /// The table of all blocks: new blocks are registered there so this round's sweep sees them
    blocks: *const SegVec<Block>,
    /// New blocks come from here
    pages: *const Pages,
    /// The last completed epoch: lines with older marks are free
    last: u32,
    /// This round's epoch
    epoch: u32,
    bump: Bump,
    /// The heap's count of bytes moved; this thread's are added when it is dropped
    total: *const AtomicUsize,
}

impl Drop for Copier {
    fn drop(&mut self) {
        // SAFETY: the counter is valid during this collection (the Copier is dropped before the collection ends)
        unsafe { &*self.total }.fetch_add(self.bump.cut(), Ordering::Relaxed);
    }
}

// SAFETY: the pointers refer to heap structures valid throughout the collection; each collector thread owns its own Copier
unsafe impl Send for Copier {}

impl Copier {
    pub fn new(targets: &Injector<Block>, blocks: &SegVec<Block>, pages: &Pages, total: &AtomicUsize, last: u32, epoch: u32) -> Self {
        Self { targets, blocks, pages, last, epoch, bump: Bump::default(), total }
    }

    /// Copy `from` whole to a new place and return the new header. SAFETY (caller): this thread claimed `from`, a small object in a block.
    pub unsafe fn copy(&self, from: *const Header) -> *const Header {
        // SAFETY: from is valid
        let bytes = unsafe { &*from }.bytes();
        let to = self.bump.take(bytes, self.last, &|| self.acquire());
        // SAFETY: to is new memory of bytes bytes; from belongs to this thread (after the claim others only read the mark word in its header)
        unsafe { core::ptr::copy_nonoverlapping(from.cast::<u8>(), to, bytes) };
        let block = Block::containing(to);
        block.set_start(to);
        block.mark_lines(to, bytes, self.epoch);
        let to = to.cast::<Header>().cast_const();
        // SAFETY: the new header is copied
        unsafe { &*to }.set_mark(self.epoch);
        to
    }

    fn acquire(&self) -> Block {
        // SAFETY: the three pointers are valid during this collection
        let (targets, blocks, pages) = unsafe { (&*self.targets, &*self.blocks, &*self.pages) };
        loop {
            match targets.steal() {
                Steal::Success(b) => {
                    // Young evacuation takes straight from the available queue: take it out and mark it used (so this young sweep reclassifies it)
                    b.unlist();
                    b.reused();
                    return b;
                }
                Steal::Retry => {}
                Steal::Empty => {
                    let b = Block::new(pages);
                    blocks.push(b);
                    return b;
                }
            }
        }
    }
}
