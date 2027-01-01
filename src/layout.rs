//! Memory layout: size constants, object headers ([`Header`]), blocks and lines.
//!
//! Heap size constants: block / line / granule / large object threshold.
//!
//! Object headers: one in front of every heap object, recording how to visit it (trace / relocate), how to finalize it, how big it is and which round marked it.
//!
//! The mark word normally holds an epoch; objects moved during evacuation use its top two bits: [`BUSY`] (a collector thread is copying it) and [`FORWARDED`] (moved;
//! the new address is written in the word that held the type). Epochs never use these two bits.
//!
//! Blocks: memory aligned to their own size, starting with metadata (line marks + the object start bitmap) followed by lines handed to small objects.
//!
//! - line marks hold epochs: during marking every live object writes this round's epoch into the lines it spans, so "line mark ≠ current epoch" means a free line
//! - the start bitmap has one bit per granule: sweeping uses it to find objects one by one and finalize the dead ones
//! - between two collections a block belongs to a single allocation buffer ([`crate::Tlab`]), so writing metadata during allocation is uncontended
use alloc::vec::Vec;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};

use crossbeam_utils::Backoff;

use crate::mark::Tracer;
use crate::pages::Pages;
use crate::sync::Panics;
use crate::types::{TypeInfo, Types};

/// Block size: blocks are aligned to their own size, so masking the low bits of an object address gives its block's start
pub const BLOCK: usize = 32 * 1024;
/// Line size: the smallest unit reclaimed; holes are found line by line
pub const LINE: usize = 256;
/// Lines per block
pub const LINES: usize = BLOCK / LINE;
/// Granule: object starts and sizes are aligned to it; also the largest alignment allowed for object data
pub const GRANULE: usize = 8;
/// Granules per block (bits in the object start bitmap)
pub const GRANULES: usize = BLOCK / GRANULE;
/// Bits per word of the start bitmap
pub const BITS: usize = u64::BITS as usize;
/// Large object threshold (bytes including the header): above it an object is allocated on its own, outside blocks
pub const LARGE: usize = BLOCK / 2;
/// Tests: whatever can be done by several threads is, however little it is. Most tests have small heaps, which would never see two collector threads at work.
const SHARE_ALL: bool = cfg!(any(miri, paragc_share_all));
/// The threads worth waking for this many blocks and large objects. The work gets shorter with each, and waking them and having them agree that nothing is left gets longer, so the best number
/// goes by the square root. Measured with rounds of a young collection, concurrent marking and a full collection, a tenth of the heap replaced in each, on a machine of 104 cores: 30 MiB did best
/// with about 7 threads, 100 MiB with 12 and 400 MiB with 25 to 50, and this gives 7, 14 and 28. One thread for every 8 blocks took 5 to 14 times the CPU time and no less time.
/// With only 8 of the cores none of the numbers tried did better than another there.
#[cfg(feature = "std")]
pub fn threads_for(units: usize) -> usize {
    if SHARE_ALL { units } else { units.isqrt() / 4 }
}
/// Items the calling thread marks or releases alone before waking the other collector threads: about the cost of waking them and agreeing that everyone is idle again
pub const SOLO_BUDGET: usize = if SHARE_ALL { 16 } else { 1 << 12 };

/// Collection trigger floor: no collection while fewer bytes than this were taken since the last one
pub const MIN_TRIGGER: usize = 4 * 1024 * 1024;
/// Collection trigger factor: collect once newly taken bytes exceed "last live bytes × this"
pub const GROWTH: usize = 2;
/// collect_if_needed: while reference counts are untrustworthy, one full collection after this many young ones (reclaiming dead old objects and recounting)
pub const YOUNG_PER_FULL: usize = 4;
/// collect_if_needed: while reference counts are trustworthy (dead old objects are reclaimed by count), only one full collection per this many young ones (for cycles and stuck counts)
pub const YOUNG_PER_FULL_RC: usize = 16;
/// Evacuation candidates: blocks with less than this many live bytes at the last sweep (half a block)
pub const EVACUATE_LIVE: usize = BLOCK / 2;
/// Evacuate only when there are at least this many candidates
pub const EVACUATE_MIN: usize = 4;
/// Evacuate at most this many blocks at once (to bound this pause)
pub const EVACUATE_MAX: usize = usize::MAX;
/// collect_if_needed: when blocks take more than FRAG_NUM / FRAG_DEN times "live + what one round may allocate", the heap is fragmented and gets a full collection (with evacuation)
pub const FRAG_NUM: usize = 3;
pub const FRAG_DEN: usize = 2;
/// Empty blocks always kept for reuse after a collection
pub const MIN_SPARE_BLOCKS: usize = 4;
/// When the last young collection kept more than NUM / DEN of what it took, this one does not move young survivors (they are promoted in place)
pub const YOUNG_COPY_NUM: usize = 3;
pub const YOUNG_COPY_DEN: usize = 5;
/// The warm pool of [`Pages`] is capped by what the last few rounds took
pub const WARM_CYCLES: usize = 4;
/// Overflow allocation looks at most at this many available blocks (for a hole that fits a medium object) before opening a new block
pub const OVERFLOW_TRIES: usize = 8;

/// Layout of `info` in the header: the low [`SIZE_BITS`] bits are the size (in granules for objects in blocks, in lines for large objects), the next [`RC_BITS`] the reference count,
/// then one bit of count parity, and the top bit marks a large object
const SIZE_BITS: u32 = 24;
const SIZE_MASK: u32 = (1 << SIZE_BITS) - 1;
const RC_BITS: u32 = 6;
const RC_SHIFT: u32 = SIZE_BITS;
/// The largest object in bytes (header, value and tail): a large object's size field counts lines, so it holds just under 4 GiB. Larger requests are refused
/// before anything is taken ([`crate::AllocError::TooLarge`]).
pub const MAX_OBJECT: usize = SIZE_MASK as usize * LINE;
/// A large object's size is a whole number of lines (allocation rounds it up), so its header can count lines; objects in blocks are at most [`LARGE`] and count granules
const _: () = assert!(LARGE <= SIZE_MASK as usize * GRANULE && MAX_OBJECT.is_multiple_of(LINE));
/// Reference count ceiling: once reached the count sticks (no more increments or decrements) and is left to tracing
const RC_MAX: u32 = (1 << RC_BITS) - 1;
const RC_MASK: u32 = RC_MAX << RC_SHIFT;
/// Which "generation" a count belongs to: flipped when a full collection recounts, invalidating old counts all at once
const PARITY_BIT: u32 = 1 << (RC_SHIFT + RC_BITS);
/// Large object (allocated on its own, not in a block)
const LARGE_BIT: u32 = 1 << 31;
/// Mark word: moved; the new address is in the `what` word
const FORWARDED: u32 = 1 << 31;
/// Mark word: a collector thread claimed it and is copying it
const BUSY: u32 = 1 << 30;
/// Epoch ceiling (must not reach the BUSY / FORWARDED bits)
pub const MAX_EPOCH: u32 = BUSY - 1;

#[repr(C)]
pub struct Header {
    /// The epoch of the last mark, or BUSY / FORWARDED
    mark: AtomicU32,
    /// Size (including the header: granules, or lines for a large object), reference count, count parity, large-object bit (see [`SIZE_BITS`] and the rest)
    info: AtomicU32,
    /// The number of the object's type ([`Types`]), with [`FINALIZE`] when it has a destructor. Once moved, the new address: nobody asks a moved object for its type.
    /// Atomic because a thread may borrow the header while another, which claimed the object, writes here
    what: AtomicU64,
}

/// [`Header::what`]: the type has a destructor, so that sweeping need not look the type up to learn that there is nothing to do
const FINALIZE: u64 = 1 << 32;

/// Header size in bytes; the object data follows it
pub const HEADER: usize = size_of::<Header>();

const _: () = assert!(HEADER.is_multiple_of(GRANULE), "object data must be granule aligned");
const _: () = assert!(HEADER == 16);

/// Result of claiming an object for evacuation.
pub enum Claim {
    /// Mine to copy
    Mine,
    /// Someone already moved it; the new header is here
    Moved(*const Header),
}

impl Header {
    /// `what`: see [`Header::what`]. `mark`: the initial mark epoch. `bytes` is at most [`MAX_OBJECT`] (allocation checks it before taking any memory), and for a large object a whole number of lines ([`Header::large_bytes`]).
    pub fn new(what: u64, bytes: usize, large: bool, mark: u32) -> Self {
        let unit = Self::unit(large);
        debug_assert!(bytes <= MAX_OBJECT && bytes.is_multiple_of(unit) && (large || bytes <= LARGE), "allocation checks and rounds the size first");
        #[expect(clippy::cast_possible_truncation, reason = "at most SIZE_MASK units")]
        let units = (bytes / unit) as u32;
        Self { mark: AtomicU32::new(mark), info: AtomicU32::new(units | if large { LARGE_BIT } else { 0 }), what: AtomicU64::new(what) }
    }

    /// The object's type. Not for moved objects.
    pub fn info(&self, types: &Types) -> &'static TypeInfo {
        #[expect(clippy::cast_possible_truncation, reason = "the number is the low half")]
        types.info(self.what.load(Ordering::Relaxed) as u32)
    }

    /// The data pointer (after the header).
    pub fn data(this: *const Self) -> *mut u8 {
        this.cast::<u8>().cast_mut().wrapping_add(HEADER)
    }

    /// Find the header from a data pointer.
    pub fn of(data: *const u8) -> *const Self {
        data.wrapping_sub(HEADER).cast()
    }

    /// The size a large object of `bytes` bytes takes: whole lines, the unit its header counts in.
    pub fn large_bytes(bytes: usize) -> usize {
        bytes.next_multiple_of(LINE)
    }

    fn unit(large: bool) -> usize {
        if large { LINE } else { GRANULE }
    }

    pub fn bytes(&self) -> usize {
        let info = self.info.load(Ordering::Relaxed);
        (info & SIZE_MASK) as usize * Self::unit(info & LARGE_BIT != 0)
    }

    pub fn is_large(&self) -> bool {
        self.info.load(Ordering::Relaxed) & LARGE_BIT != 0
    }

    /// Returns true the first time it is marked this round (only one thread gets true).
    pub fn mark(&self, epoch: u32) -> bool {
        self.mark.load(Ordering::Relaxed) != epoch && self.mark.swap(epoch, Ordering::AcqRel) != epoch
    }

    pub fn is_marked(&self, epoch: u32) -> bool {
        self.mark.load(Ordering::Acquire) == epoch
    }

    /// Increment the reference count (`parity` is the current count's parity: a mismatch means an old count from the previous generation, so it starts from 1). Unchanged once stuck.
    pub fn rc_inc(&self, parity: bool) {
        let parity = if parity { PARITY_BIT } else { 0 };
        let mut word = self.info.load(Ordering::Relaxed);
        loop {
            let rc = if word & PARITY_BIT == parity { (word & RC_MASK) >> RC_SHIFT } else { 0 };
            if rc == RC_MAX {
                return;
            }
            let new = (word & !(RC_MASK | PARITY_BIT)) | parity | ((rc + 1) << RC_SHIFT);
            match self.info.compare_exchange_weak(word, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return,
                Err(now) => word = now,
            }
        }
    }

    /// As [`Header::rc_inc`], but the caller guarantees it is the only one changing counts right now (single-threaded marking: mutators do not touch counts and the decrement queue is empty):
    /// a plain read, compute and write instead of a locked atomic read-modify-write (once per edge while recounting; that is what single-threaded marking saves).
    pub fn rc_inc_exclusive(&self, parity: bool) {
        let parity = if parity { PARITY_BIT } else { 0 };
        let word = self.info.load(Ordering::Relaxed);
        let rc = if word & PARITY_BIT == parity { (word & RC_MASK) >> RC_SHIFT } else { 0 };
        if rc < RC_MAX {
            self.info.store((word & !(RC_MASK | PARITY_BIT)) | parity | ((rc + 1) << RC_SHIFT), Ordering::Relaxed);
        }
    }

    /// Decrement the reference count; true when it reaches 0. Stuck counts, counts from the old generation and counts already 0 stay as they are and return false.
    pub fn rc_dec(&self, parity: bool) -> bool {
        let parity = if parity { PARITY_BIT } else { 0 };
        let mut word = self.info.load(Ordering::Relaxed);
        loop {
            if word & PARITY_BIT != parity {
                return false;
            }
            let rc = (word & RC_MASK) >> RC_SHIFT;
            if rc == RC_MAX || rc == 0 {
                return false;
            }
            let new = (word & !RC_MASK) | ((rc - 1) << RC_SHIFT);
            match self.info.compare_exchange_weak(word, new, Ordering::AcqRel, Ordering::Relaxed) {
                Ok(_) => return rc == 1,
                Err(now) => word = now,
            }
        }
    }

    /// Make the reference count stick (`parity` is the current count's parity): later increments and decrements change nothing, and only tracing can reclaim it.
    /// Used for targets of weak references: release by count runs in the background, concurrently with mutators, and could not clear the weak references first.
    pub fn rc_stick(&self, parity: bool) {
        let parity = if parity { PARITY_BIT } else { 0 };
        self.info.try_update(Ordering::AcqRel, Ordering::Relaxed, |word| Some((word & !(RC_MASK | PARITY_BIT)) | parity | RC_MASK)).ok();
    }

    /// The count is stuck with this parity (see [`Header::rc_stick`]): sticking it again would change nothing.
    pub fn rc_stuck(&self, parity: bool) -> bool {
        let parity = if parity { PARITY_BIT } else { 0 };
        let word = self.info.load(Ordering::Relaxed);
        word & PARITY_BIT == parity && word & RC_MASK == RC_MASK
    }

    /// Stick the count unless it is already stuck with this parity (a plain read first: sticking takes a locked read-modify-write).
    pub fn rc_stick_once(&self, parity: bool) {
        if !self.rc_stuck(parity) {
            self.rc_stick(parity);
        }
    }

    /// Already moved (not finalized and not counted live when sweeping).
    pub fn is_forwarded(&self) -> bool {
        self.mark.load(Ordering::Acquire) & FORWARDED != 0
    }

    /// A newly copied header: marked with this round.
    pub fn set_mark(&self, epoch: u32) {
        self.mark.store(epoch, Ordering::Release);
    }

    /// Evacuation: claim the right to copy; wait while someone else is copying, and get the new address once someone else has moved it.
    pub fn claim(&self) -> Claim {
        let backoff = Backoff::new();
        loop {
            let word = self.mark.load(Ordering::Acquire);
            if word & FORWARDED != 0 {
                return Claim::Moved(self.forwardee());
            }
            if word & BUSY != 0 {
                backoff.snooze();
                continue;
            }
            if self.mark.compare_exchange_weak(word, BUSY, Ordering::AcqRel, Ordering::Acquire).is_ok() {
                return Claim::Mine;
            }
        }
    }

    /// Copy done: write the new address and publish it. SAFETY (caller): this thread claimed it ([`Claim::Mine`]).
    pub unsafe fn forward(this: *const Self, to: *const Self) {
        // SAFETY: this is valid
        let this = unsafe { &*this };
        // Other threads do not use this word before seeing FORWARDED (Release / Acquire)
        this.what.store(to.expose_provenance() as u64, Ordering::Relaxed);
        this.mark.store(FORWARDED, Ordering::Release);
    }

    /// After marking: the current header if alive (the new header if moved), None if not marked with `epoch`.
    pub fn survivor(this: *const Self, epoch: u32) -> Option<*const Self> {
        // SAFETY: the caller passes a header of this heap that has not been swept yet
        let h = unsafe { &*this };
        if h.is_forwarded() { Some(h.forwardee()) } else { h.is_marked(epoch).then_some(this) }
    }

    pub fn forwardee(&self) -> *const Self {
        // Called only after seeing FORWARDED, so the new address is written
        #[expect(clippy::cast_possible_truncation, reason = "written from an address")]
        core::ptr::with_exposed_provenance(self.what.load(Ordering::Relaxed) as usize)
    }

    /// Give the object the number that `info`, its type, has in `types`. SAFETY (caller): not moved, and nobody else uses the heap.
    #[cfg(all(filed, not(miri)))]
    pub unsafe fn renumber(&self, types: &Types, info: &'static TypeInfo) {
        self.what.store(Self::what(types, info), Ordering::Relaxed);
    }

    /// What the headers of objects of a type say of it in the heap `types` belongs to.
    pub fn what(types: &Types, info: &'static TypeInfo) -> u64 {
        u64::from(types.number(info)) | if info.drop.is_some() { FINALIZE } else { 0 }
    }

    /// The number of the object's type. Not for moved objects.
    #[cfg(all(filed, not(miri)))]
    pub fn number(&self) -> u32 {
        #[expect(clippy::cast_possible_truncation, reason = "the number is the low half")]
        let number = self.what.load(Ordering::Relaxed) as u32;
        number
    }

    /// Visit the object's data (trace or relocate). SAFETY (caller): the object is alive, of the heap `types` belongs to; when relocating the caller holds it exclusively.
    pub unsafe fn visit(this: *const Self, types: &Types, t: &mut Tracer<'_>) {
        // SAFETY: see above; the function was generated for the object's own type
        unsafe { ((*this).info(types).visit)(Self::data(this), t) };
    }

    /// Finalize the object's data. SAFETY (caller): the object is dead, of the heap `types` belongs to, never used again, and was not moved.
    pub unsafe fn finalize(this: *const Self, types: &Types) {
        // SAFETY: see above
        let h = unsafe { &*this };
        if h.what.load(Ordering::Relaxed) & FINALIZE != 0
            && let Some(drop) = h.info(types).drop
        {
            // SAFETY: the function was generated for the object's own type
            unsafe { drop(Self::data(this)) };
        }
    }
}

#[repr(C)]
struct Meta {
    /// The epoch at which each line was last occupied by a live object
    lines: [AtomicU32; LINES],
    /// Object starts: one bit per granule
    starts: [AtomicU64; GRANULES / BITS],
    /// Live bytes at the last sweep; [`REUSED`] once handed to an allocation buffer (or just opened) (unknown, not an evacuation candidate)
    live: AtomicU32,
    /// Evacuate this round: live objects in it move when traced
    evacuate: AtomicBool,
    /// On the available queue (keeps a block from being queued twice)
    listed: AtomicBool,
}

/// [`Meta::live`]: the block was taken for allocation again, so the live bytes from the last sweep no longer count
const REUSED: u32 = u32::MAX;

/// Result of sweeping a block.
#[derive(Clone, Copy)]
pub enum State {
    /// No live objects
    Empty,
    /// Still has free lines
    Recyclable,
    /// No free lines
    Full,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Block(NonNull<Meta>);

// SAFETY: a block is a separate piece of heap memory; the metadata is all atomics, and cross-thread access to object data is covered by Trace: Send + Sync
unsafe impl Send for Block {}
// SAFETY: as above
unsafe impl Sync for Block {}

impl Block {
    /// The first line after the metadata that can hold objects
    pub const FIRST_LINE: usize = size_of::<Meta>().div_ceil(LINE);

    /// A new block (from `pages`): only the metadata is zeroed (line mark 0 predates every epoch, so every line is free); the object area is not cleared — allocation never relies on zeroed memory,
    /// so untouched pages never fault in.
    pub fn new(pages: &Pages) -> Self {
        let b = Self(pages.take().cast());
        // SAFETY: just taken and owned; the metadata is all atomics, and all zeros is a valid value
        unsafe { b.0.as_ptr().write_bytes(0, 1) };
        b.reused();
        b
    }

    /// Handed to an allocation buffer: the live bytes from the last sweep no longer count.
    pub fn reused(self) {
        self.meta().live.store(REUSED, Ordering::Relaxed);
    }

    /// Live bytes as of the last sweep, if nothing was allocated since.
    pub fn live_since_sweep(self) -> Option<usize> {
        let live = self.meta().live.load(Ordering::Relaxed);
        (live != REUSED).then_some(live as usize)
    }

    /// About to go on the available queue: true only if it was not there already.
    pub fn list(self) -> bool {
        !self.meta().listed.swap(true, Ordering::AcqRel)
    }

    /// Taken off the available queue.
    pub fn unlist(self) {
        self.meta().listed.store(false, Ordering::Release);
    }

    /// Clear the object start at `p` (reference counting released it).
    pub fn clear_start(self, p: *const u8) {
        let g = self.offset(p) / GRANULE;
        self.meta().starts[g / BITS].fetch_and(!(1 << (g % BITS)), Ordering::Relaxed);
    }

    /// Recompute line marks from the old objects still present (mark epoch = `epoch`) (blocks in which reference counting released objects): their lines get `epoch` and the rest become free;
    /// young objects' lines are not marked (the young trace in the same pause marks the survivors, and sweeping reclaims the dead).
    /// If the block was taken for allocation after its last sweep (it may hold unswept dead young objects): keep that state and return false, leaving it to the young sweep to classify;
    /// otherwise record the live bytes and return whether it has free lines (so it can go straight back on the available queue).
    /// SAFETY (caller): no mutators (heap held exclusively), and the objects marked in the start bitmap are not finalized yet.
    pub unsafe fn recompute_lines(self, epoch: u32) -> bool {
        let meta = self.meta();
        let reused = meta.live.load(Ordering::Relaxed) == REUSED;
        for line in &meta.lines {
            line.store(0, Ordering::Relaxed);
        }
        let mut live = 0;
        for p in self.objects() {
            // SAFETY: the places marked in the start bitmap hold objects not yet finalized
            let h = unsafe { &*p };
            if h.is_marked(epoch) {
                self.mark_lines(p.cast(), h.bytes(), epoch);
                live += h.bytes();
            }
        }
        if reused {
            return false;
        }
        meta.live.store(u32::try_from(live).unwrap_or(REUSED - 1), Ordering::Relaxed);
        meta.lines[Self::FIRST_LINE..].iter().any(|l| l.load(Ordering::Relaxed) != epoch)
    }

    /// Where objects begin, as the start bitmap has it.
    pub fn objects(self) -> impl Iterator<Item = *const Header> {
        (0..GRANULES / BITS).flat_map(move |w| {
            let bits = self.meta().starts[w].load(Ordering::Relaxed);
            core::iter::successors(Some(bits), |bits| Some(bits & bits.wrapping_sub(1))).take_while(|&bits| bits != 0).map(move |bits| self.base().wrapping_add((w * BITS + bits.trailing_zeros() as usize) * GRANULE).cast::<Header>().cast_const())
        })
    }

    /// The parts that hold something after a collection with `epoch`: the metadata, then each run of lines in use.
    #[cfg(all(filed, not(miri)))]
    pub fn parts(self, epoch: u32) -> Vec<(NonNull<u8>, usize)> {
        let used = |i: usize| i < Self::FIRST_LINE || self.meta().lines[i].load(Ordering::Relaxed) == epoch;
        let mut parts = Vec::new();
        let mut from = 0;
        while let Some(start) = (from..LINES).find(|&i| used(i)) {
            from = (start..LINES).find(|&i| !used(i)).unwrap_or(LINES);
            parts.push((NonNull::new(self.line(start)).expect("a block is somewhere"), (from - start) * LINE));
        }
        parts
    }

    /// The block at `p` as it was saved right after a collection with `epoch`: on no queue, and whether it has free lines.
    /// SAFETY (caller): a block saved in this memory, which nobody uses yet.
    #[cfg(all(filed, not(miri)))]
    pub unsafe fn restore(p: NonNull<u8>, epoch: u32) -> (Self, bool) {
        let block = Self(p.cast());
        block.unlist();
        block.meta().evacuate.store(false, Ordering::Relaxed);
        (block, block.hole(Self::FIRST_LINE, epoch).is_some())
    }

    pub fn set_evacuate(self) {
        self.meta().evacuate.store(true, Ordering::Relaxed);
    }

    pub fn is_evacuating(self) -> bool {
        self.meta().evacuate.load(Ordering::Relaxed)
    }

    /// Give it back to `pages` (physical memory returns to the system). SAFETY (caller): the block comes from the same `pages`, holds no live objects (the dead are finalized) and is never used again.
    pub unsafe fn release(self, pages: &Pages) {
        // SAFETY: see above
        unsafe { pages.give(self.0.cast()) };
    }

    /// The block containing an address (the address must be in some block).
    pub fn containing(p: *const u8) -> Self {
        let base = p.map_addr(|a| a & !(BLOCK - 1)).cast_mut().cast::<Meta>();
        // SAFETY: a block start is never 0
        Self(unsafe { NonNull::new_unchecked(base) })
    }

    fn meta(&self) -> &Meta {
        // SAFETY: the metadata stays valid while the block lives
        unsafe { self.0.as_ref() }
    }

    fn base(self) -> *mut u8 {
        self.0.as_ptr().cast()
    }

    /// Start of line `i` (`i == LINES` is the end of the block).
    pub fn line(self, i: usize) -> *mut u8 {
        self.base().wrapping_add(i * LINE)
    }

    fn offset(self, p: *const u8) -> usize {
        p.addr() - self.base().addr()
    }

    /// Mark the lines spanned by `[p, p + bytes)`.
    pub fn mark_lines(self, p: *const u8, bytes: usize, epoch: u32) {
        let first = self.offset(p) / LINE;
        let last = (self.offset(p) + bytes - 1) / LINE;
        for line in &self.meta().lines[first..=last] {
            line.store(epoch, Ordering::Relaxed);
        }
    }

    /// Record that an object starts at `p`.
    pub fn set_start(self, p: *const u8) {
        let g = self.offset(p) / GRANULE;
        self.meta().starts[g / BITS].fetch_or(1 << (g % BITS), Ordering::Relaxed);
    }

    /// The start bit of the object at `p`: its word (valid as long as the block lives) and bit.
    pub fn start_bit(self, p: *const u8) -> (*const AtomicU64, u64) {
        let g = self.offset(p) / GRANULE;
        (&raw const self.meta().starts[g / BITS], 1 << (g % BITS))
    }

    /// Give whole pages of free lines (line mark older than `epoch`) back to the system (page 0 holds the metadata and is left alone).
    /// Allocating there later faults pages in again (zeroed; allocation does not rely on contents). Linux only (not under Miri).
    /// SAFETY (caller): nothing in the free lines is still needed (dead objects are finalized) and no mutator uses this block.
    pub unsafe fn discard_free_lines(self, epoch: u32, pages: &Pages) {
        #[cfg(all(mapped, target_os = "linux", not(miri)))]
        {
            /// Lines per page
            const PER_PAGE: usize = PAGE / LINE;
            let mut from = PER_PAGE.max(Self::FIRST_LINE);
            while let Some((start, end)) = self.hole(from, epoch) {
                let first = start.next_multiple_of(PER_PAGE);
                let last = end / PER_PAGE * PER_PAGE;
                if first < last {
                    // SAFETY: the whole pages lie in this block's free lines; see above
                    unsafe { pages.discard(NonNull::new_unchecked(self.line(first)), (last - first) * LINE) };
                }
                from = end;
            }
        }
        #[cfg(not(all(mapped, target_os = "linux", not(miri))))]
        let _ = (self, epoch, pages);
    }

    /// Whether there is a hole (run of free lines) that fits `bytes` bytes.
    pub fn has_hole(self, bytes: usize, epoch: u32) -> bool {
        let need = bytes.div_ceil(LINE);
        let mut from = Self::FIRST_LINE;
        while let Some((start, end)) = self.hole(from, epoch) {
            if end - start >= need {
                return true;
            }
            from = end;
        }
        false
    }

    /// Prefetch the cache lines holding each object header in the block (sweeping reads headers one by one and the block is usually not cached: without prefetching every object is a miss,
    /// and the next header's address depends on the next bit in the bitmap, so out-of-order execution cannot overlap them).
    #[cfg_attr(not(target_arch = "x86_64"), expect(clippy::unused_self, reason = "prefetches only on x86-64"))]
    fn prefetch_headers(self) {
        #[cfg(target_arch = "x86_64")]
        {
            /// Cache line
            const LINE_BYTES: usize = 64;
            let mut last = usize::MAX;
            for (w, word) in self.meta().starts.iter().enumerate() {
                let mut bits = word.load(Ordering::Relaxed);
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let at = (w * BITS + bit) * GRANULE / LINE_BYTES;
                    if at != last {
                        last = at;
                        // SAFETY: prefetching does not access memory; the address is in the block
                        unsafe { core::arch::x86_64::_mm_prefetch::<{ core::arch::x86_64::_MM_HINT_T0 }>(self.base().wrapping_add(at * LINE_BYTES).cast()) };
                    }
                }
            }
        }
    }

    /// The first hole (a run of free lines) from line `from` on, as the line range `[start, end)`.
    /// Free line = line mark older than the last completed epoch `epoch`: during concurrent marking the marker writes newer epochs into live lines, and those are not free either.
    pub fn hole(self, from: usize, epoch: u32) -> Option<(usize, usize)> {
        let lines = &self.meta().lines;
        let free = |i: usize| lines[i].load(Ordering::Relaxed) < epoch;
        let start = (from..LINES).find(|&i| free(i))?;
        let end = (start..LINES).find(|&i| !free(i)).unwrap_or(LINES);
        Some((start, end))
    }

    /// Sweep: finalize the objects not marked with this round's epoch (moved ones are not finalized), clear their start bits, and return the block's state, its live bytes, and the bytes that
    /// left the heap with the dead.
    /// With `deferred`, dead objects are not finalized on the spot but their header addresses are put there (the caller must finalize them before handing the block out).
    /// SAFETY (caller): marking is done and no mutator uses this block.
    pub unsafe fn sweep(self, epoch: u32, types: &Types, panics: &Panics, mut deferred: Option<&mut Vec<usize>>) -> (State, usize, usize) {
        let mut live = 0;
        let mut gone = 0;
        self.prefetch_headers();
        let starts = &self.meta().starts;
        // The word looked at, and of it the starts still to look at and those of dead objects
        let (mut w, mut bits, mut dead) = (0, starts[0].load(Ordering::Relaxed), 0u64);
        panics.through(|| {
            loop {
                while bits != 0 {
                    let bit = bits.trailing_zeros() as usize;
                    bits &= bits - 1;
                    let header = self.base().wrapping_add((w * BITS + bit) * GRANULE).cast::<Header>().cast_const();
                    // SAFETY: every place marked in the start bitmap is an initialized object
                    let h = unsafe { &*header };
                    if h.is_forwarded() {
                        // The live one is the moved copy; the old one only has its start bit cleared
                        dead |= 1 << bit;
                    } else if h.is_marked(epoch) {
                        live += h.bytes();
                    } else {
                        gone += h.bytes();
                        dead |= 1 << bit;
                        match deferred.as_deref_mut() {
                            Some(list) => list.push(header.expose_provenance()),
                            // SAFETY: not marked ⇒ unreachable from the roots, nobody uses it again
                            None => unsafe { Header::finalize(header, types) },
                        }
                    }
                }
                if dead != 0 {
                    starts[w].fetch_and(!dead, Ordering::Relaxed);
                    dead = 0;
                }
                w += 1;
                if w == starts.len() {
                    return;
                }
                bits = starts[w].load(Ordering::Relaxed);
            }
        });
        let lines = &self.meta().lines[Self::FIRST_LINE..];
        let used = lines.iter().filter(|l| l.load(Ordering::Relaxed) == epoch).count();
        let state = match used {
            0 => State::Empty,
            n if n == lines.len() => State::Full,
            _ => State::Recyclable,
        };
        self.meta().live.store(u32::try_from(live).unwrap_or(REUSED - 1), Ordering::Relaxed);
        self.meta().evacuate.store(false, Ordering::Relaxed);
        (state, live, gone)
    }
}

/// Page size: free lines are given back by whole pages
#[cfg(all(mapped, target_os = "linux", not(miri)))]
pub const PAGE: usize = 4096;
