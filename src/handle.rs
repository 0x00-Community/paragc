//! Pointers and handles: [`ScopeLocal`] / [`Slot`] / [`ScopeGlobal`] / [`Weak`] / [`Far`].
//!
//! The heap pointer [`ScopeLocal`] and the atomic pointer slot [`Slot`].
//!
//! Roots: a [`ScopeGlobal`] is a strong handle that can be held outside a scope (and across threads); collection starts from all roots.
//! A weak reference [`Weak`] can likewise be held outside a scope but keeps nothing alive: every collection clears unmarked targets after marking.
//!
//! The root table is an append-only array of slots: new roots take a slot inside a scope (reusing freed slots first), and dropping a handle clears its slot and returns the index.
//! Free slots are compacted into a read-only array only during collection (no mutators), and scopes take them with an atomic cursor, so it is lock free with no ABA.
//!
//! Cross-heap references [`Far`]: within one process, an object of one heap points directly at an object of another heap, with no copying and no indirection table.
//!
//! - Creating one takes a slot in the target heap's root table (also its entry table) and records the holder heap; the slot is returned when the holding object is finalized.
//!   When the target heap collects on its own the entry is a root, and the block holding the entry object is not evacuated (the other heap stores a direct pointer that cannot be rewritten).
//! - The brand `'a` is the holder heap's scope brand: a `Far` can only be put into that heap's objects and cannot escape the scope.
//! - Reading takes the target heap's [`Scope`]: proof of being inside the target heap's scope right now (the object is neither swept nor moved).
//! - Cycles across heaps (A's object points to B through a Far and B's points back) cannot be reclaimed by single collections; collect them together with [`crate::Heap::collect_group`].
use core::cell::{Cell, UnsafeCell};
use core::fmt;
use core::marker::PhantomData;
use core::ops::Deref;
use core::ptr::{NonNull, null_mut};
use core::sync::atomic::{AtomicPtr, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use crate::heap::{HeapInternal, ScopeInternal};
use crate::layout::Header;
use crate::mark::TracerInternal;
use crate::sync::{PushList, SegVec};
use crate::{Heap, Scope, Trace, Tracer};

/// Brand: `'scope` is invariant, so a `ScopeLocal` cannot escape the [`crate::Heap::scope`] closure.
pub type Invariant<'scope> = PhantomData<Cell<&'scope ()>>;

/// An invariant lifetime brand that can cross threads (the Cell in [`Invariant`] cannot)
pub type Tag<'a> = fn(&'a ()) -> &'a ();

/// The brand of a handle with two lifetimes and a type brand `B`
type Branded<'a, 'b, B> = PhantomData<(Tag<'a>, Tag<'b>, fn() -> B)>;

/// The brand of a ScopeLocal: borrows `&'scope T`, plus invariance over `'scope`
type LocalBrand<'heap, 'scope, T> = PhantomData<(&'scope T, Tag<'scope>, Tag<'heap>)>;

/// A pointer to a heap object, valid only within one scope (`'scope` is that call's brand). Objects may move only during stop-the-world collections (between two scopes).
///
/// Its layout is guaranteed to be one `NonNull<T>` (`#[repr(transparent)]`), so `Option<ScopeLocal<'_, '_, T>>` is also pointer sized.
#[repr(transparent)]
pub struct ScopeLocal<'heap, 'scope, T> {
    ptr: NonNull<T>,
    _brand: LocalBrand<'heap, 'scope, T>,
}

// SAFETY: a ScopeLocal only gives out &T, and T: Trace requires Send + Sync
unsafe impl<T: Send + Sync> Send for ScopeLocal<'_, '_, T> {}
// SAFETY: as above
unsafe impl<T: Send + Sync> Sync for ScopeLocal<'_, '_, T> {}

impl<T> Clone for ScopeLocal<'_, '_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for ScopeLocal<'_, '_, T> {}

/// [`ScopeLocal`] operations for this crate only: the trait lives in a private module and is not exported, so it is unreachable outside the crate.
pub trait ScopeLocalInternal {
    type Data;

    /// # Safety
    /// `ptr` is the data pointer of a live object in this heap, with the correct brand.
    unsafe fn from_data(ptr: *mut Self::Data) -> Self;

    fn header(self) -> *const Header;
}

impl<T> ScopeLocalInternal for ScopeLocal<'_, '_, T> {
    type Data = T;

    unsafe fn from_data(ptr: *mut T) -> Self {
        // SAFETY: see the trait's documentation
        Self { ptr: unsafe { NonNull::new_unchecked(ptr) }, _brand: PhantomData }
    }

    fn header(self) -> *const Header {
        Header::of(self.ptr.as_ptr().cast())
    }
}

impl<'heap, 'scope, T> ScopeLocal<'heap, 'scope, T> {
    pub fn as_ptr(self) -> *const T {
        self.ptr.as_ptr()
    }

    /// Get a `ScopeLocal` back from a data pointer (the result of [`ScopeLocal::as_ptr`]), for example decoded from a NaN-boxed value.
    ///
    /// # Safety
    /// `ptr` must be the data pointer of a live object in this heap, obtained from [`ScopeLocal::as_ptr`] within the current scope (brand `'scope`):
    /// stop-the-world collections move objects, so an address obtained in an earlier scope may be stale now.
    ///
    /// When such a raw address is stored in a heap object, the collector cannot see it: the object's [`crate::Trace`] impl must turn it back into a `ScopeLocal` with `from_raw` and report it to
    /// [`crate::Tracer::edge`] (tracing), and in `relocate` hand it to [`crate::Tracer::relocate`] and write the returned new address back (evacuation moves objects);
    /// otherwise the object is collected as garbage, or left as a dangling address after it moves.
    pub unsafe fn from_raw(ptr: *const T) -> Self {
        // SAFETY: see above; the data pointer is non-null
        unsafe { Self::from_data(ptr.cast_mut()) }
    }

    /// The same object as a `U`, for example the header that objects of several types start with. That `U` has no edges when `T` has some does not compile: a collection
    /// that comes along a slot of type `U` would not look for them. Write `U`'s [`crate::Trace`] by hand then, and leave its `NO_EDGES` false.
    ///
    /// # Safety
    /// The object's data must be valid as a `U`.
    ///
    /// ```compile_fail
    /// #[derive(paragc::Trace)]
    /// struct Tag(u8);
    ///
    /// fn tag<'heap, 'scope>(o: paragc::ScopeLocal<'heap, 'scope, paragc::Slot<'heap, 'scope, u8>>) -> paragc::ScopeLocal<'heap, 'scope, Tag> {
    ///     unsafe { o.cast() }
    /// }
    ///
    /// paragc::Heap::new(core::num::NonZeroUsize::MIN, |mut heap| heap.scope(|s| _ = tag(s.alloc(paragc::Slot::default()))));
    /// ```
    pub unsafe fn cast<U: crate::Trace>(self) -> ScopeLocal<'heap, 'scope, U>
    where
        T: crate::Trace,
    {
        const { assert!(T::NO_EDGES || !U::NO_EDGES, "a type with NO_EDGES cannot stand for one that has edges") };
        // SAFETY: the same object, which the caller says is a `U`
        unsafe { ScopeLocal::from_raw(self.as_ptr().cast()) }
    }

    /// A reference valid for all of `'scope`.
    pub fn get(self) -> &'scope T {
        // SAFETY: collection happens only outside a scope, so the object stays alive and in place during 'scope
        unsafe { self.ptr.as_ref() }
    }

    pub fn ptr_eq(a: Self, b: Self) -> bool {
        a.ptr == b.ptr
    }
}

impl<T> Deref for ScopeLocal<'_, '_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        // SAFETY: as for get
        unsafe { self.ptr.as_ref() }
    }
}

impl<T: fmt::Debug> fmt::Debug for ScopeLocal<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&**self, f)
    }
}

/// An atomic nullable pointer slot: edges an object needs to change go here (`Trace` requires `Sync`, so `Cell<ScopeLocal>` will not do).
///
/// Writes take a [`Scope`]: during concurrent marking the overwritten old value goes to the collector through the write barrier (snapshot at the beginning);
/// normally a slot in an old object is logged the first time it is written each round, and collection settles reference counts as "new value +1, last counted value −1".
#[repr(C)]
pub struct Slot<'heap, 'scope, T> {
    /// The pointer as a word (see [`word_pointer`])
    word: AtomicU64,
    /// The value last counted in the reference count (an address) | [`LOGGED`]; [`UNCOUNTED`] = not counted (a slot in a young object, counted only from promotion on)
    counted: AtomicUsize,
    _brand: PhantomData<ScopeLocal<'heap, 'scope, T>>,
}

/// [`Slot::counted`]: this slot is not reference counted and its object is still young (the write barrier need not record it)
pub const UNCOUNTED: usize = usize::MAX;
/// [`Slot::counted`]: this slot is not reference counted, but its object has been traced by a collection (it is old, so writing a young value must be recorded).
/// Every larger value also means uncounted ([`REMEMBERED`] may be set in it)
pub const PROMOTED: usize = !(LOGGED | REMEMBERED);
/// Lowest bit of [`Slot::counted`]: logged this round (addresses are granule aligned, so the low bits are free)
pub const LOGGED: usize = 1;
/// Second bit of [`Slot::counted`]: in the remembered set. Whoever takes the set clears it ([`RawSlot::forget`]): a slot left with it would not be recorded again, and what is written into it lost
pub const REMEMBERED: usize = 1 << 1;

/// A slot holds a "word": a word whose top 13 bits are all 1 (`>= WORD_POINTER_MIN`) is a GC pointer whose low 48 bits are the object data's address (user-space addresses fit);
/// 0 is empty; every other word is not a pointer and is interpreted by the user (numbers, booleans…: NaN-boxed values can go into a [`WordSlot`] as they are).
/// [`Slot`] tags its pointers with [`RAW_TAG`].
pub const WORD_POINTER_MIN: u64 = 0xFFF8 << 48;
/// Low 48 bits of a word: the address in a pointer word
pub const WORD_PAYLOAD: u64 = (1 << 48) - 1;
/// The tag [`Slot`] puts on pointers (the highest one in the pointer range; the others are left to users to tell types apart)
pub const RAW_TAG: u64 = 0xFFFF << 48;

/// The GC pointer in a word (object data address); `None` if it is not a pointer.
#[inline]
pub fn word_pointer(word: u64) -> Option<*mut u8> {
    (word >= WORD_POINTER_MIN).then(|| core::ptr::with_exposed_provenance_mut((word & WORD_PAYLOAD) as usize))
}

/// Replace the pointer in a word, keeping the tag (rewritten to the new address during evacuation).
#[inline]
fn word_with_pointer(word: u64, data: *const u8) -> u64 {
    debug_assert!(word >= WORD_POINTER_MIN, "only pointer words are rewritten");
    (word & !WORD_PAYLOAD) | data.expose_provenance() as u64
}

/// A type-erased slot: for logging by the write barrier and settling during collection (same layout as [`Slot`] and [`WordSlot`]).
#[repr(C)]
pub struct RawSlot {
    pub word: AtomicU64,
    pub counted: AtomicUsize,
}

impl RawSlot {
    /// The header of the object a word points at.
    fn header(word: u64) -> Option<*const Header> {
        word_pointer(word).map(|p| Header::of(p))
    }

    /// Point at the moved object (`to` is the new header); only during a pause (no mutators).
    pub fn relocate(&self, to: *const Header) {
        let w = self.word.load(Ordering::Acquire);
        self.word.store(word_with_pointer(w, Header::data(to)), Ordering::Release);
    }

    fn uncounted(c: usize) -> bool {
        c >= PROMOTED
    }

    fn from_counted(c: usize) -> Option<*const Header> {
        let addr = c & !(LOGGED | REMEMBERED);
        (!Self::uncounted(c) && addr != 0).then(|| Header::of(core::ptr::with_exposed_provenance::<u8>(addr)))
    }

    /// Written: which lists the caller has to put the slot on, as [`LOGGED`] and [`REMEMBERED`], each once per round however often it is written. Counted slots are logged;
    /// a slot of an old object is remembered when a young object was written into it (`young`, asked only when that matters). A young object's slots go on neither: the young collection reaches them from the object.
    ///
    /// `marking`: concurrent marking may change the word at the same time. Otherwise only other writers can, and a plain store does (an atomic exchange would cost more than all the rest of a write):
    /// both see the slot unlisted and both list it, or the flag of one is lost and the slot is listed again; taking a slot twice from either list changes nothing.
    #[inline]
    pub fn note(&self, marking: bool, young: impl Fn() -> bool) -> usize {
        let mut c = self.counted.load(Ordering::Relaxed);
        loop {
            if c == UNCOUNTED {
                return 0;
            }
            let log = if Self::uncounted(c) { 0 } else { LOGGED & !c };
            let remember = if c & REMEMBERED == 0 && young() { REMEMBERED } else { 0 };
            let new = log | remember;
            if new == 0 {
                return 0;
            }
            if !marking {
                self.counted.store(c | new, Ordering::Relaxed);
                return new;
            }
            match self.counted.compare_exchange_weak(c, c | new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return new,
                Err(now) => c = now,
            }
        }
    }

    /// Taken off the remembered set; only during a pause (no mutators).
    pub fn forget(&self) {
        self.counted.store(self.counted.load(Ordering::Relaxed) & !REMEMBERED, Ordering::Relaxed);
    }

    /// A collection traced the object holding it (while uncounted): from now on it is an old object and the write barrier must record it.
    pub fn promote(&self) {
        // Failure ⇒ already not young (counted or promoted), nothing to change
        let _ = self.counted.compare_exchange(UNCOUNTED, PROMOTED, Ordering::Relaxed, Ordering::Relaxed);
    }

    /// Clear the logged flag (dropping a log while counts are untrustworthy).
    pub fn unlog(&self) {
        self.counted.fetch_and(!LOGGED, Ordering::AcqRel);
    }

    /// Switch to counting the current value; returns (current value, last counted value).
    pub fn recount(&self) -> (Option<*const Header>, Option<*const Header>) {
        let p = word_pointer(self.word.load(Ordering::Acquire));
        let prev = self.counted.swap(p.map_or(0, <*mut u8>::expose_provenance), Ordering::AcqRel);
        (p.map(|p| Header::of(p.cast_const())), Self::from_counted(prev))
    }

    /// The slot's current value.
    pub fn current(&self) -> Option<*const Header> {
        Self::header(self.word.load(Ordering::Acquire))
    }

    /// The last counted value (decremented when the object holding it is released).
    pub fn counted(&self) -> Option<*const Header> {
        Self::from_counted(self.counted.load(Ordering::Acquire))
    }
}

impl<T> Default for Slot<'_, '_, T> {
    fn default() -> Self {
        Self { word: AtomicU64::new(0), counted: AtomicUsize::new(UNCOUNTED), _brand: PhantomData }
    }
}

impl<'heap, 'scope, T> From<Option<ScopeLocal<'heap, 'scope, T>>> for Slot<'heap, 'scope, T> {
    fn from(v: Option<ScopeLocal<'heap, 'scope, T>>) -> Self {
        Self { word: AtomicU64::new(Self::raw(v)), counted: AtomicUsize::new(UNCOUNTED), _brand: PhantomData }
    }
}

impl<'heap, 'scope, T> From<ScopeLocal<'heap, 'scope, T>> for Slot<'heap, 'scope, T> {
    fn from(v: ScopeLocal<'heap, 'scope, T>) -> Self {
        Some(v).into()
    }
}

impl<'heap, 'scope, T> Slot<'heap, 'scope, T> {
    fn raw(v: Option<ScopeLocal<'heap, 'scope, T>>) -> u64 {
        v.map_or(0, |g| RAW_TAG | g.ptr.as_ptr().expose_provenance() as u64)
    }

    fn wrap(word: u64) -> Option<ScopeLocal<'heap, 'scope, T>> {
        // SAFETY: the slot only ever held Gcs of the same brand, and the object is referenced by the slot's object
        word_pointer(word).map(|p| unsafe { ScopeLocal::from_data(p.cast()) })
    }

    pub fn get(&self) -> Option<ScopeLocal<'heap, 'scope, T>> {
        Self::wrap(self.word.load(Ordering::Acquire))
    }

    pub fn set(&self, m: &Scope<'heap, '_>, v: Option<ScopeLocal<'heap, 'scope, T>>) {
        self.swap(m, v);
    }

    pub fn swap(&self, m: &Scope<'heap, '_>, v: Option<ScopeLocal<'heap, 'scope, T>>) -> Option<ScopeLocal<'heap, 'scope, T>> {
        let new = Self::raw(v);
        let old = self.word.swap(new, Ordering::AcqRel);
        m.written(self.raw_slot(), RawSlot::header(old), RawSlot::header(new));
        Self::wrap(old)
    }

    /// Swap in `new` only if the slot holds `current`; on failure returns the slot's value.
    pub fn compare_exchange(&self, m: &Scope<'heap, '_>, current: Option<ScopeLocal<'heap, 'scope, T>>, new: Option<ScopeLocal<'heap, 'scope, T>>) -> Result<Option<ScopeLocal<'heap, 'scope, T>>, Option<ScopeLocal<'heap, 'scope, T>>> {
        let new = Self::raw(new);
        let done = self.word.compare_exchange(Self::raw(current), new, Ordering::AcqRel, Ordering::Acquire);
        // Write barrier: the overwritten old value (concurrent marking's snapshot), the new value written (a young object ⇒ record this slot, young collections start from it),
        // and reference count logging (a slot in an old object written for the first time this round)
        if let Ok(old) = done {
            m.written(self.raw_slot(), RawSlot::header(old), RawSlot::header(new));
        }
        done.map(Self::wrap).map_err(Self::wrap)
    }
}

/// A slot holding any "word" (see [`word_pointer`]): the user's own value encoding (such as NaN-boxing) goes in as is, and GC pointers in the word are still traced,
/// rewritten during evacuation and counted. As large as a [`Slot`] (the word + the last counted value), one word less than "a value word + a [`Slot`]".
///
/// Writes come only from the one mutator holding its object (one slot is never written by two threads at once), so a write is a read and a store, not an atomic swap.
#[repr(C)]
pub struct WordSlot<'heap, 'scope> {
    word: AtomicU64,
    counted: AtomicUsize,
    _brand: PhantomData<ScopeLocal<'heap, 'scope, ()>>,
}

impl<'heap> WordSlot<'heap, '_> {
    /// A new slot holding `word` (its object is still young, uncounted).
    pub fn new(word: u64) -> Self {
        Self { word: AtomicU64::new(word), counted: AtomicUsize::new(UNCOUNTED), _brand: PhantomData }
    }

    #[inline]
    pub fn get(&self) -> u64 {
        self.word.load(Ordering::Acquire)
    }

    /// Write `word`: goes through the write barrier (see [`Slot`]) when the old or new value holds a pointer (and they are not the same object).
    #[inline]
    pub fn set(&self, m: &Scope<'heap, '_>, word: u64) {
        let old = self.word.load(Ordering::Relaxed);
        self.word.store(word, Ordering::Release);
        let (o, n) = (RawSlot::header(old), RawSlot::header(word));
        if o != n {
            m.written(self.raw_slot(), o, n);
        }
    }

    /// Write with exclusive access (not yet in the heap, or during a pause)
    pub fn set_mut(&mut self, word: u64) {
        *self.word.get_mut() = word;
    }

    fn raw_slot(&self) -> &RawSlot {
        // SAFETY: WordSlot and RawSlot are both repr(C) with fields of the same types in the same order
        unsafe { &*(&raw const *self).cast::<RawSlot>() }
    }
}

impl fmt::Debug for WordSlot<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WordSlot({:#x})", self.get())
    }
}

/// [`WordSlot`] operations for this crate only.
pub trait WordSlotInternal {
    fn raw(&self) -> &RawSlot;
}

impl WordSlotInternal for WordSlot<'_, '_> {
    fn raw(&self) -> &RawSlot {
        self.raw_slot()
    }
}

/// [`Slot`] operations for this crate only (as [`ScopeLocalInternal`]).
pub trait SlotInternal<'scope> {
    type Data;

    /// The type-erased view.
    fn raw_slot(&self) -> &RawSlot;
}

impl<'scope, T> SlotInternal<'scope> for Slot<'_, 'scope, T> {
    type Data = T;

    fn raw_slot(&self) -> &RawSlot {
        // SAFETY: Slot and RawSlot are both repr(C) with fields of the same types in the same order
        unsafe { &*(&raw const *self).cast::<RawSlot>() }
    }
}

impl<T: fmt::Debug> fmt::Debug for Slot<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Slot").field(&self.get()).finish()
    }
}

/// Rebrand a type carrying `'heap` and `'scope`: a [`ScopeGlobal`] or [`Weak`] has no `'scope`, and the reading scope's borrow is put back on when reading it.
/// Declare it with [`brand!`](crate::brand).
pub trait Brand {
    type Of<'heap: 'scope, 'scope>: Trace + 'scope;
}

/// Declare a brand type: `brand!(pub NodeB = for<'heap, 'scope> Node<'heap, 'scope>);`
#[macro_export]
macro_rules! brand {
    ($(#[$meta:meta])* $vis:vis $name:ident = for<$h:lifetime, $l:lifetime> $ty:ty) => {
        $(#[$meta])*
        $vis struct $name;
        impl $crate::Brand for $name {
            type Of<$h: $l, $l> = $ty;
        }
    };
}

/// A root slot: the object header pointer (null when free) + the holder.
#[derive(Default)]
#[repr(C)]
pub struct Entry {
    ptr: AtomicPtr<Header>,
    /// The heap holding this root (the identity of the heap the [`crate::Far`] lives in); [`NO_HOLDER`] for a plain [`ScopeGlobal`]
    holder: AtomicUsize,
}

/// [`Entry::holder`]: belongs to no heap (a plain [`ScopeGlobal`])
pub const NO_HOLDER: usize = 0;

impl Entry {
    pub fn load(&self) -> *mut Header {
        self.ptr.load(Ordering::Acquire)
    }

    pub fn store(&self, header: *mut Header) {
        self.ptr.store(header, Ordering::Release);
    }
}

/// The root table, which is also the heap's entry table: objects pointed to directly from other heaps through [`crate::Far`] each take a slot here, recording the holder.
#[derive(Default)]
pub struct RootTable {
    /// One slot per root
    slots: SegVec<Entry>,
    /// Slot indexes returned by dropped handles (merged into ready at the next collection)
    returned: PushList<usize>,
    /// Reusable free slot indexes: changed only during collection, read only during a scope
    ready: UnsafeCell<Vec<usize>>,
    /// Next index of ready not yet taken
    cursor: AtomicUsize,
    /// Weak tables: (slot, incarnation) of notifying slots cleared by a collection, for [`Scope::take_cleared`]
    cleared: PushList<(usize, usize)>,
    /// Weak tables: the last incarnation handed to a notifying slot (kept in its holder word; 0 = not notifying)
    incarnations: AtomicUsize,
}

// SAFETY: ready changes only during collection (heap held exclusively, no mutators) and is read only during a scope; the rest are atomics / lock-free structures
unsafe impl Sync for RootTable {}
// SAFETY: as above
unsafe impl Send for RootTable {}

impl RootTable {
    /// Take a slot for `header` (only inside one of this heap's scopes). `holder`: the holder heap, [`NO_HOLDER`] for a plain root.
    pub fn claim(&self, header: *const Header, holder: usize) -> usize {
        // SAFETY: ready does not change during a scope
        let ready = unsafe { &*self.ready.get() };
        let i = self.cursor.fetch_add(1, Ordering::AcqRel);
        match ready.get(i).and_then(|&slot| self.slots.get(slot).map(|s| (slot, s))) {
            Some((slot, s)) => {
                // Write the holder before publishing the pointer: readers read the pointer (Acquire) before the holder
                s.holder.store(holder, Ordering::Relaxed);
                s.store(header.cast_mut());
                slot
            }
            None => self.slots.push(Entry { ptr: AtomicPtr::new(header.cast_mut()), holder: AtomicUsize::new(holder) }),
        }
    }

    pub fn slot(&self, i: usize) -> &Entry {
        self.slots.get(i).expect("root slot indexes come from claim")
    }

    /// A handle is dropped: clear the slot and return its index (at any time, on any thread).
    pub fn release(&self, i: usize) {
        let slot = self.slot(i);
        slot.store(null_mut());
        // Weak tables: a dropped slot no longer notifies (its clears logged earlier are skipped by take_cleared)
        slot.holder.store(NO_HOLDER, Ordering::Relaxed);
        self.returned.push(i);
    }

    /// A weak table: a fresh incarnation for a notifying slot (never [`NO_HOLDER`]).
    fn incarnation(&self) -> usize {
        loop {
            let n = self.incarnations.fetch_add(1, Ordering::Relaxed).wrapping_add(1);
            if n != NO_HOLDER {
                return n;
            }
        }
    }

    /// A weak table: the slot `i` was cleared by a collection (no mutators); notifying slots are logged.
    fn cleared(&self, i: usize, slot: &Entry) {
        let incarnation = slot.holder.load(Ordering::Relaxed);
        if incarnation != NO_HOLDER {
            self.cleared.push((i, incarnation));
        }
    }

    /// Evacuating collections: hand each root to `f` (mark, moving if needed) and change it to the new address returned.
    /// Handles may be dropped on other threads meanwhile (clearing the slot), hence the CAS: a cleared slot is not written back.
    /// Blocks holding entry objects (pointed to directly from other heaps) were taken off evacuation beforehand ([`RootTable::pinned`]), so they do not move.
    pub fn relocate(&self, mut f: impl FnMut(*const Header) -> *const Header) {
        for slot in self.slots.iter() {
            let old = slot.load();
            if old.is_null() {
                continue;
            }
            let new = f(old.cast_const());
            if !core::ptr::eq(old, new) {
                let _ = slot.ptr.compare_exchange(old, new.cast_mut(), Ordering::AcqRel, Ordering::Acquire);
            }
        }
    }

    /// Hand each object pointed to directly from another heap to `f`. SAFETY (caller): no mutators.
    pub unsafe fn pinned(&self, mut f: impl FnMut(*const Header)) {
        for slot in self.slots.iter() {
            let p = slot.load();
            if !p.is_null() && slot.holder.load(Ordering::Relaxed) != NO_HOLDER {
                f(p.cast_const());
            }
        }
    }

    /// During collection: compact the free slots and return every root. SAFETY (caller): no mutators (heap held exclusively).
    pub unsafe fn settle(&self) -> Vec<*const Header> {
        // SAFETY: see above
        unsafe { self.settle_outside(|_| false) }
    }

    /// As [`RootTable::settle`], but entries whose holder satisfies `inside` are not roots (Fars in the heaps collected together, whose liveness tracing decides).
    pub unsafe fn settle_outside(&self, inside: impl Fn(usize) -> bool) -> Vec<*const Header> {
        // SAFETY: see settle
        unsafe { self.recycle() };
        self.slots
            .iter()
            .filter_map(|s| {
                let p = s.load();
                (!p.is_null() && !inside(s.holder.load(Ordering::Relaxed))).then_some(p.cast_const())
            })
            .collect()
    }

    /// Merge returned slot indexes into the reusable ones (dropping the ones taken). SAFETY (caller): no mutators.
    unsafe fn recycle(&self) {
        // SAFETY: see above: ready changes only here
        let ready = unsafe { &mut *self.ready.get() };
        let used = self.cursor.swap(0, Ordering::AcqRel).min(ready.len());
        ready.drain(..used);
        ready.extend(self.returned.take());
    }

    /// The objects of the non-empty entries.
    pub fn entries(&self) -> impl Iterator<Item = *const Header> {
        self.slots.iter().map(Entry::load).filter(|p| !p.is_null()).map(<*mut Header>::cast_const)
    }

    /// The handle table after marking and before sweeping: entries whose object was not marked with `epoch` are cleared and reused, moved ones rewritten to the new address, and live objects
    /// get stuck counts (handles are not counted, so reference counting must never release an object with an entry). SAFETY (caller): as [`RootTable::clear_unreached`].
    pub unsafe fn reap(&self, epoch: u32, parity: bool) {
        for (i, slot) in self.slots.iter().enumerate() {
            let old = slot.load();
            if old.is_null() {
                continue;
            }
            if let Some(new) = Header::survivor(old, epoch) {
                // SAFETY: a live object
                unsafe { &*new }.rc_stick(parity);
                slot.store(new.cast_mut());
            } else {
                slot.store(null_mut());
                self.returned.push(i);
            }
        }
        // SAFETY: see above
        unsafe { self.recycle() };
    }

    /// A weak table ([`Weak`] slots) after marking and before sweeping: targets not marked with `epoch` are cleared, moved ones rewritten to the new address;
    /// live targets get stuck counts (`parity` is the current count's parity). Handles may be dropped on other threads meanwhile (clearing the slot), hence the CAS.
    /// SAFETY (caller): no mutators; marking (including evacuation) is done and sweeping has not started, so the memory of the objects in the slots is still there.
    pub unsafe fn clear_unreached(&self, epoch: u32, parity: bool) {
        // SAFETY: see above
        unsafe { self.recycle() };
        for (i, slot) in self.slots.iter().enumerate() {
            let old = slot.load();
            if old.is_null() {
                continue;
            }
            let new = Header::survivor(old, epoch);
            if let Some(new) = new {
                // SAFETY: a live object
                unsafe { &*new }.rc_stick(parity);
            }
            let new = new.map_or(null_mut(), <*const Header>::cast_mut);
            if !core::ptr::eq(old, new) && slot.ptr.compare_exchange(old, new, Ordering::AcqRel, Ordering::Acquire).is_ok() && new.is_null() {
                self.cleared(i, slot);
            }
        }
    }

    /// After a group collection: entries whose holder satisfies `inside` and whose target was not marked — the Far holding it is dead (live Fars were traced and marked their targets) —
    /// are cleared, so the next collection does not use them as roots and touch reclaimed objects before the holder sweeps that Far. SAFETY (caller): no mutators.
    pub unsafe fn clear_dead(&self, inside: impl Fn(usize) -> bool, epoch: u32) {
        for slot in self.slots.iter() {
            let p = slot.load();
            // SAFETY: every non-null slot holds an object of this heap; the collection has not swept, so the memory is there
            if !p.is_null() && inside(slot.holder.load(Ordering::Relaxed)) && !unsafe { &*p }.is_marked(epoch) {
                let _ = slot.ptr.compare_exchange(p, null_mut(), Ordering::AcqRel, Ordering::Relaxed);
            }
        }
    }
}

/// A reference to an object allocated with [`Scope::alloc_handle`], pointing at the object's entry in the heap's handle table instead of at the object.
///
/// - The handle never changes when the object moves: only the entry is rewritten. Equality, hashing and [`Handle::id`] use the entry, so they stay valid across collections
///   (hash tables keyed by handles need no rehashing, generated code may embed the id as a constant).
/// - Stored in objects it is a strong edge, like [`ScopeLocal`]; writing it needs no barrier, so it can sit in plain fields and in [`HandleSlot`]s.
/// - Reading costs one load more than a [`ScopeLocal`]: entry, then object. Within one scope, resolve it once with [`Handle::get`] and keep the `ScopeLocal`.
///
/// Like `ScopeLocal` it carries the scope brand `'scope` and cannot escape the closure; outside, keep the object with a [`ScopeGlobal`].
#[repr(transparent)]
pub struct Handle<'heap, 'scope, T> {
    entry: NonNull<Entry>,
    _brand: LocalBrand<'heap, 'scope, T>,
}

// SAFETY: as ScopeLocal: only shared references to T are handed out, and the entry is an atomic
unsafe impl<T: Send + Sync> Send for Handle<'_, '_, T> {}
// SAFETY: as above
unsafe impl<T: Send + Sync> Sync for Handle<'_, '_, T> {}

impl<T> Clone for Handle<'_, '_, T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T> Copy for Handle<'_, '_, T> {}

impl<T> PartialEq for Handle<'_, '_, T> {
    fn eq(&self, other: &Self) -> bool {
        self.entry == other.entry
    }
}

impl<T> Eq for Handle<'_, '_, T> {}

impl<T> core::hash::Hash for Handle<'_, '_, T> {
    fn hash<H: core::hash::Hasher>(&self, state: &mut H) {
        self.entry.hash(state);
    }
}

/// Operations for this crate only.
pub trait HandleInternal {
    /// SAFETY (caller): `entry` is an entry of the heap's handle table holding an object of type `T`.
    unsafe fn from_entry(entry: &Entry) -> Self;

    /// The entry's current header.
    fn header(self) -> *const Header;
}

impl<T> HandleInternal for Handle<'_, '_, T> {
    unsafe fn from_entry(entry: &Entry) -> Self {
        Self { entry: NonNull::from(entry), _brand: PhantomData }
    }

    fn header(self) -> *const Header {
        // SAFETY: entries live as long as the heap, and the brand keeps this handle inside one of its scopes
        unsafe { self.entry.as_ref() }.load()
    }
}

impl<'heap, 'scope, T> Handle<'heap, 'scope, T> {
    /// The object. Objects do not move within a scope, so the `ScopeLocal` stays valid for the rest of it.
    #[inline]
    pub fn get(self) -> ScopeLocal<'heap, 'scope, T> {
        // SAFETY: a handle reachable inside a scope keeps its entry filled with a live object of type T
        unsafe { ScopeLocal::from_data(Header::data(HandleInternal::header(self)).cast()) }
    }

    /// The identity: the address of the entry. Never changes while the object lives; after the object dies the entry (and the id) may be reused by a new object.
    #[inline]
    pub fn id(self) -> usize {
        self.entry.as_ptr().expose_provenance()
    }

    /// Turn an id back into a handle within the same kind of scope, for ids stored as plain words (NaN-boxed values, constants in generated code).
    ///
    /// # Safety
    /// `id` comes from [`Handle::id`] of a handle to a `T` in this heap, and the object is still alive: something the collector traces holds the handle
    /// (the word itself is invisible to the collector, so the holder must also keep a traced [`Handle`] or report it from [`crate::Trace`]).
    #[inline]
    pub unsafe fn from_id(id: usize) -> Self {
        // SAFETY: an id is the address of an entry (see above)
        Self { entry: unsafe { NonNull::new_unchecked(core::ptr::with_exposed_provenance_mut(id)) }, _brand: PhantomData }
    }
}

impl<T> Deref for Handle<'_, '_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        self.get().get()
    }
}

impl<T: fmt::Debug> fmt::Debug for Handle<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("Handle").field(&**self).finish()
    }
}

/// A rewritable field holding a [`Handle`] or nothing. Writing needs no mutator and no barrier.
#[repr(transparent)]
pub struct HandleSlot<'heap, 'scope, T> {
    entry: AtomicPtr<Entry>,
    _brand: LocalBrand<'heap, 'scope, T>,
}

impl<T> Default for HandleSlot<'_, '_, T> {
    fn default() -> Self {
        Self { entry: AtomicPtr::new(null_mut()), _brand: PhantomData }
    }
}

impl<'heap, 'scope, T> From<Option<Handle<'heap, 'scope, T>>> for HandleSlot<'heap, 'scope, T> {
    fn from(v: Option<Handle<'heap, 'scope, T>>) -> Self {
        Self { entry: AtomicPtr::new(Self::raw(v)), _brand: PhantomData }
    }
}

impl<'heap, 'scope, T> From<Handle<'heap, 'scope, T>> for HandleSlot<'heap, 'scope, T> {
    fn from(v: Handle<'heap, 'scope, T>) -> Self {
        Some(v).into()
    }
}

impl<'heap, 'scope, T> HandleSlot<'heap, 'scope, T> {
    fn raw(v: Option<Handle<'heap, 'scope, T>>) -> *mut Entry {
        v.map_or(null_mut(), |h| h.entry.as_ptr())
    }

    pub fn get(&self) -> Option<Handle<'heap, 'scope, T>> {
        NonNull::new(self.entry.load(Ordering::Acquire)).map(|entry| Handle { entry, _brand: PhantomData })
    }

    pub fn set(&self, v: Option<Handle<'heap, 'scope, T>>) {
        self.entry.store(Self::raw(v), Ordering::Release);
    }
}

impl<T: fmt::Debug> fmt::Debug for HandleSlot<'_, '_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("HandleSlot").field(&self.get()).finish()
    }
}

/// A root owned by a scope: while it lives its object is not collected, and collections inside the scope rewrite it when the object moves, so it stays valid
/// across them (a [`ScopeLocal`] does not). `'life` is the scope it belongs to; [`ScopeGlobal`] is the heap's own, `ScopeGlobal<'heap, 'heap, B>`.
/// Make one with [`Scope::scope_out`] (or [`Scope::global`]) and read it in any scope inside it with [`Scope::scope_in`].
pub struct ScopeGlobal<'heap, 'life, B: Brand> {
    table: Arc<RootTable>,
    slot: usize,
    _brand: Branded<'heap, 'life, B>,
}

impl<B: Brand> Drop for ScopeGlobal<'_, '_, B> {
    fn drop(&mut self) {
        self.table.release(self.slot);
    }
}

// SAFETY: the handle itself holds no ScopeLocal; it is a root
unsafe impl<B: Brand> Trace for ScopeGlobal<'_, '_, B> {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut crate::Tracer<'_>) {}
}

impl<'heap, 'life> Scope<'heap, 'life> {
    /// Keep an object for the whole heap: a root of the outermost scope.
    pub fn global<'s, B: Brand>(&'s self, v: ScopeLocal<'heap, 's, B::Of<'heap, 's>>) -> ScopeGlobal<'heap, 'heap, B> {
        self.scope_out(v)
    }

    /// Carry an object out to an enclosing scope `'outer` (this scope itself, any scope around it, or the heap): the result is a root that collections rewrite,
    /// valid until that scope ends.
    pub fn scope_out<'s, 'outer, B: Brand>(&'s self, v: ScopeLocal<'heap, 's, B::Of<'heap, 's>>) -> ScopeGlobal<'heap, 'outer, B>
    where
        'heap: 'outer,
        'outer: 'life,
    {
        let table = self.heap().roots().clone();
        let slot = table.claim(v.header(), NO_HOLDER);
        ScopeGlobal { table, slot, _brand: PhantomData }
    }

    /// Bring an object of an enclosing scope (or a [`ScopeGlobal`]) into this one as a direct pointer.
    pub fn scope_in<'s, B: Brand>(&'s self, g: &ScopeGlobal<'heap, '_, B>) -> ScopeLocal<'heap, 's, B::Of<'heap, 's>> {
        assert!(Arc::ptr_eq(&g.table, self.heap().roots()), "this ScopeGlobal does not belong to this heap");
        let header = g.table.slot(g.slot).load();
        // SAFETY: the root slot holds an object made with the same B and kept alive by this root
        unsafe { ScopeLocal::from_data(Header::data(header).cast()) }
    }

    /// Point the root at another object.
    pub fn set<'s, B: Brand>(&'s self, g: &ScopeGlobal<'heap, '_, B>, v: ScopeLocal<'heap, 's, B::Of<'heap, 's>>) {
        assert!(Arc::ptr_eq(&g.table, self.heap().roots()), "this ScopeGlobal does not belong to this heap");
        g.table.slot(g.slot).store(v.header().cast_mut());
    }
}

/// A weak handle: keeps nothing alive; once the object is collected [`Scope::upgrade`] gives None. Like [`ScopeGlobal`] it carries no `'scope`, so it can be stored anywhere
/// (including inside heap objects) and passed across threads. Create it with [`Scope::weak`].
///
/// Every collection (full, young, the end of concurrent marking, group) clears weak references to unmarked targets after marking and before sweeping, and rewrites moved ones to the new address;
/// so within any scope a weak reference is either empty or points at a live object.
/// A young object without strong references dies at the next young collection; an old one (its count stuck by the weak reference, see [`crate::Heap::collect_young`]) waits for a full collection.
pub struct Weak<'heap, B: Brand> {
    /// The heap's weak table
    table: Arc<RootTable>,
    slot: usize,
    _brand: PhantomData<(fn() -> B, Tag<'heap>)>,
}

impl<B: Brand> Weak<'_, B> {
    /// The target has been collected (and stays so). No scope needed; when false the target may still die at the next collection.
    pub fn is_cleared(&self) -> bool {
        self.table.slot(self.slot).load().is_null()
    }

    /// Its identity among the heap's live weak references, as reported by [`Scope::take_cleared`] (for one made with [`Scope::weak_notify`]).
    pub fn id(&self) -> WeakId {
        WeakId { slot: self.slot, incarnation: self.table.slot(self.slot).holder.load(Ordering::Relaxed) }
    }
}

/// Identifies a [`Weak`] while it exists ([`Weak::id`], [`Scope::take_cleared`]); ids of dropped weak references may be reused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WeakId {
    slot: usize,
    incarnation: usize,
}

impl<B: Brand> Drop for Weak<'_, B> {
    fn drop(&mut self) {
        self.table.release(self.slot);
    }
}

// SAFETY: the handle itself holds no ScopeLocal and has no strong edge to its target
unsafe impl<B: Brand> Trace for Weak<'_, B> {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut crate::Tracer<'_>) {}
}

impl<'heap> Scope<'heap, '_> {
    /// Make a weak reference to an object.
    ///
    /// From the next collection on the target's reference count sticks (no more release by count, left to tracing): release by count runs in the background concurrently with mutators and could not clear
    /// weak references first. Counts stick when each pause processes the weak table, before the decrements computed in that pause, so it is not released by count before then.
    pub fn weak<'s, B: Brand>(&'s self, gc: ScopeLocal<'heap, 's, B::Of<'heap, 's>>) -> Weak<'heap, B> {
        let table = self.heap().weaks().clone();
        let slot = table.claim(gc.header(), NO_HOLDER);
        Weak { table, slot, _brand: PhantomData }
    }

    /// As [`Scope::weak`], and the collection that clears it reports it to [`Scope::take_cleared`] (dropping it reports nothing).
    pub fn weak_notify<'s, B: Brand>(&'s self, gc: ScopeLocal<'heap, 's, B::Of<'heap, 's>>) -> Weak<'heap, B> {
        let table = self.heap().weaks().clone();
        let incarnation = table.incarnation();
        let slot = table.claim(gc.header(), incarnation);
        Weak { table, slot, _brand: PhantomData }
    }

    /// Hand `f` the id of each [`Scope::weak_notify`] reference cleared by collections since the last call, once each; ones already dropped are skipped.
    pub fn take_cleared(&self, mut f: impl FnMut(WeakId)) {
        let table = self.heap().weaks();
        for (slot, incarnation) in table.cleared.take() {
            let entry = table.slot(slot);
            if entry.load().is_null() && entry.holder.load(Ordering::Relaxed) == incarnation {
                f(WeakId { slot, incarnation });
            }
        }
    }

    /// The object a weak reference points at; None once collected. An object obtained during concurrent marking counts as referenced (it gets marked) and does not die this round.
    pub fn upgrade<'s, B: Brand>(&'s self, weak: &Weak<'heap, B>) -> Option<ScopeLocal<'heap, 's, B::Of<'heap, 's>>> {
        assert!(Arc::ptr_eq(&weak.table, self.heap().weaks()), "this Weak does not belong to this heap");
        let header = weak.table.slot(weak.slot).load();
        if header.is_null() {
            return None;
        }
        // Read barrier: snapshot at the beginning only marks objects strongly reachable at the snapshot; one taken from a weak reference and stored into a black object would be missed
        self.reached(header);
        // SAFETY: non-null slots of the weak table point at live objects (each collection clears the dead before sweeping), of the type B it was created with
        Some(unsafe { ScopeLocal::from_data(Header::data(header).cast()) })
    }
}

/// A direct pointer to an object in another heap, stored in an object of the holder heap (`'heap`, `'scope` are the holder's).
pub struct Far<'heap, 'scope, B: Brand> {
    /// The target heap's root table: the slot taken lives here; the Arc makes returning the slot safe even when the target heap is dropped first
    table: Arc<RootTable>,
    slot: usize,
    /// The target object's header (entry objects are not evacuated, so it does not change)
    ptr: NonNull<Header>,
    _brand: Branded<'heap, 'scope, B>,
}

// SAFETY: only shared references to B::Of are given out, and B::Of: Trace requires Send + Sync; the root table is thread safe
unsafe impl<B: Brand> Send for Far<'_, '_, B> {}
// SAFETY: as above
unsafe impl<B: Brand> Sync for Far<'_, '_, B> {}

impl<'heap, 'scope, B: Brand> Far<'heap, 'scope, B> {
    /// `holder`: the holder heap (this Far goes into one of its objects); `target`: the heap containing `gc`, which must differ (edges within a heap use [`crate::Slot`]).
    pub fn new<'t, 'b>(holder: &'scope Scope<'heap, '_>, target: &'b Scope<'t, '_>, gc: ScopeLocal<'t, 'b, B::Of<'t, 'b>>) -> Self {
        assert!(holder.heap().id() != target.heap().id(), "edges within one heap use Slot, not Far");
        let table = target.heap().roots().clone();
        let slot = table.claim(gc.header(), holder.heap().id());
        // SAFETY: a ScopeLocal's header is non-null
        let ptr = unsafe { NonNull::new_unchecked(gc.header().cast_mut()) };
        Self { table, slot, ptr, _brand: PhantomData }
    }

    /// The target object; `m` must be the target heap's mutator.
    pub fn get<'t, 'b>(&self, m: &'b Scope<'t, '_>) -> ScopeLocal<'t, 'b, B::Of<'t, 'b>> {
        assert!(Arc::ptr_eq(&self.table, m.heap().roots()), "this Far does not point into this heap");
        // SAFETY: the slot keeps the object alive and entry objects do not move; m proves we are inside the target heap's scope; B is the same as at creation
        unsafe { ScopeLocal::from_data(Header::data(self.ptr.as_ptr()).cast()) }
    }

    /// Whether the target object is in `heap`.
    pub fn points_into(&self, heap: &Heap<'_>) -> bool {
        Arc::ptr_eq(&self.table, heap.roots())
    }

    fn report(&self, t: &mut Tracer<'_>) {
        t.far(Arc::as_ptr(&self.table).addr(), self.ptr.as_ptr());
    }
}

impl<B: Brand> Drop for Far<'_, '_, B> {
    fn drop(&mut self) {
        self.table.release(self.slot);
    }
}

// SAFETY: no edges into the holder heap; in a group collection the target is reported to the collector
unsafe impl<B: Brand> Trace for Far<'_, '_, B> {
    fn trace(&self, t: &mut Tracer<'_>) {
        self.report(t);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        self.report(t);
    }
}
