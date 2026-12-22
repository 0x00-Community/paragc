//! Storage units: what a heap takes, counted in one place, and the hooks called when that changes in a way the host watches.
//!
//! Two measures, both worked out when asked for:
//!
//! - total: what the heap holds, its blocks whole (free lines, holes and spare blocks included), its large objects and the bytes charged outside it
//! - effective: what its objects take of that, headers included; an object counts from its allocation until it is swept or released, so garbage not yet collected counts
//!
//! Allocation buffers gather the bytes they cut and hand them over when they take a block and when their scope ends, so allocating an object costs nothing more.
//! What other threads' open scopes cut from their current holes is therefore missing from the effective measure, at most two blocks each.
//!
//! Hooks sit in a function table ([`FnTable`]) under a number the host picks. Usage is looked at when a block is taken, a large object made, bytes charged and a sweep
//! finished; a table without hooks costs one length check there.
use core::marker::PhantomData;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::sync::Arc;
use std::time::Instant;

use functable::{FnSet, FnTable, Obj, This};

use crate::layout::BLOCK;

/// Bytes in one storage unit.
pub const BYTES_PER_SU: usize = 128 << 10;

/// What a heap takes, in storage units of 128 KiB, each rounded up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SuUsage {
    /// What the heap holds: whole blocks with their free space, large objects, and the bytes charged outside it
    pub total: usize,
    /// What its objects take of that, without free space and fragmentation. Garbage counts until it is collected
    pub effective: usize,
}

/// Which part of [`SuUsage`] a trigger looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SuMeasure {
    Total,
    Effective,
}

/// The change a trigger waits for, at each level (`su`) the hook was set with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SuEdge {
    /// Usage reaches `su` or more, from below. Usage already there when the hook is set counts as reaching it
    Rising,
    /// Usage falls below `su`, from `su` or more
    Falling,
    /// Usage grows by `su` or more within the time given (at least 8 ms; growth is measured from the lowest usage in it, to an eighth of its length). After a call
    /// growth is measured from there
    Growth { within: Duration },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SuTrigger {
    pub measure: SuMeasure,
    pub edge: SuEdge,
}

/// What a hook is told.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SuEvent {
    /// The number the hook was set under
    pub watch: u32,
    /// Which of its levels, counted from 0 in the order they were given
    pub level: usize,
    /// That level, in units
    pub su: usize,
    pub usage: SuUsage,
}

/// Bytes an object owns outside its heap, counted by the heap ([`crate::Heap::charge_external`], [`crate::Heap::charge_held`]) until this is dropped. It holds no reference to the heap itself,
/// only to its counter, so it can be dropped on any thread and outlive the heap.
#[derive(Debug)]
pub struct ExternalCharge {
    counter: Arc<AtomicUsize>,
    bytes: usize,
}

impl ExternalCharge {
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// Charge `bytes` more, for memory that grew where the heap is not at hand. They count in what the heap takes from now on, but not towards its next collection,
    /// and its hooks see them the next time they look.
    pub fn grow(&mut self, bytes: usize) {
        self.counter.fetch_add(bytes, Ordering::Relaxed);
        self.bytes += bytes;
    }

    /// Take `other` into this charge, for memory that grew: both must be charged to the same heap, in the same way.
    ///
    /// # Panics
    ///
    /// If `other` is charged to another heap, or one is from [`crate::Heap::charge_external`] and the other from [`crate::Heap::charge_held`].
    pub fn merge(&mut self, mut other: Self) {
        assert!(Arc::ptr_eq(&self.counter, &other.counter), "charges of two heaps or two kinds cannot be merged");
        self.bytes += core::mem::take(&mut other.bytes);
    }

    /// Give back `bytes` of this charge now (all of it at most), for memory that shrank.
    pub fn release(&mut self, bytes: usize) {
        let bytes = bytes.min(self.bytes);
        self.counter.fetch_sub(bytes, Ordering::Relaxed);
        self.bytes -= bytes;
    }
}

impl Drop for ExternalCharge {
    fn drop(&mut self) {
        self.counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
}

/// The bytes behind the units, apart from the blocks held (counted where they are handed out, by [`crate::layout::Pages`]).
#[derive(Default)]
pub struct Footprint {
    /// Bytes of the objects in blocks
    small: AtomicUsize,
    /// Bytes of the large objects
    large: AtomicUsize,
    /// Bytes charged outside the heap; shared with the charges, which give theirs back when dropped, on any thread
    external: Arc<AtomicUsize>,
    /// As `external`, for what the host does not want among its buffers ([`crate::Heap::charge_held`])
    held: Arc<AtomicUsize>,
}

impl Footprint {
    pub fn small_made(&self, bytes: usize) {
        self.small.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn small_died(&self, bytes: usize) {
        self.small.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub fn large_made(&self, bytes: usize) {
        self.large.fetch_add(bytes, Ordering::Relaxed);
    }

    pub fn large_died(&self, bytes: usize) {
        self.large.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub fn external(&self) -> usize {
        self.external.load(Ordering::Relaxed)
    }

    /// Bytes charged outside the heap, both kinds.
    pub fn outside(&self) -> usize {
        self.external() + self.held.load(Ordering::Relaxed)
    }

    pub fn charge_external(&self, bytes: usize) -> ExternalCharge {
        Self::charge(&self.external, bytes)
    }

    pub fn charge_held(&self, bytes: usize) -> ExternalCharge {
        Self::charge(&self.held, bytes)
    }

    fn charge(counter: &Arc<AtomicUsize>, bytes: usize) -> ExternalCharge {
        counter.fetch_add(bytes, Ordering::Relaxed);
        ExternalCharge { counter: Arc::clone(counter), bytes }
    }

    pub fn is_charged(&self, charge: &ExternalCharge) -> bool {
        [&self.external, &self.held].iter().any(|c| Arc::ptr_eq(c, &charge.counter))
    }

    /// Bytes held, with `blocks` blocks.
    pub fn total(&self, blocks: usize) -> usize {
        blocks * BLOCK + self.large.load(Ordering::Relaxed) + self.outside()
    }

    /// Bytes of the objects in the heap.
    pub fn objects(&self) -> usize {
        self.small.load(Ordering::Relaxed) + self.large.load(Ordering::Relaxed)
    }

    /// Bytes its objects take, in it and outside.
    pub fn effective(&self) -> usize {
        self.objects() + self.outside()
    }

    pub fn usage(&self, blocks: usize) -> SuUsage {
        SuUsage { total: self.total(blocks).div_ceil(BYTES_PER_SU), effective: self.effective().div_ceil(BYTES_PER_SU) }
    }
}

/// What the table calls; every fitting closure is one.
trait SuHook {
    fn call(&self, event: &SuEvent);
}

impl<F: Fn(&SuEvent)> SuHook for F {
    fn call(&self, event: &SuEvent) {
        self(event);
    }
}

/// The functions of a [`SuHook`] whose type is forgotten.
#[derive(Clone, Copy, FnSet)]
#[fnset(SuHook + Send + Sync)]
struct SuHookFns {
    call: fn(This<'_>, &SuEvent),
}

/// An owned hook of any type.
struct Hook<'heap> {
    obj: Obj<'heap, SuHookFns>,
    /// The box `obj` points into, and what frees it
    owned: NonNull<()>,
    free: unsafe fn(NonNull<()>),
    _owns: PhantomData<&'heap ()>,
}

// SAFETY: it owns a hook that is Send + Sync (required by `Hook::new`), and is dropped only once
unsafe impl Send for Hook<'_> {}
// SAFETY: as above
unsafe impl Sync for Hook<'_> {}

impl<'heap> Hook<'heap> {
    fn new<H: SuHook + Send + Sync + 'heap>(hook: H) -> Self {
        /// SAFETY (caller): `p` is a `Box<H>` given up with `Box::into_raw`, not used again.
        unsafe fn free<H>(p: NonNull<()>) {
            // SAFETY: see above
            drop(unsafe { Box::from_raw(p.cast::<H>().as_ptr()) });
        }
        let owned = NonNull::from(Box::leak(Box::new(hook)));
        // SAFETY: the box stays where it is until this is dropped, and `obj` is not handed out
        let obj = Obj::new(unsafe { owned.as_ref() });
        Self { obj, owned: owned.cast(), free: free::<H>, _owns: PhantomData }
    }

    fn call(&self, event: &SuEvent) {
        let (fns, this) = self.obj.parts();
        (fns.call)(this, event);
    }
}

impl Drop for Hook<'_> {
    fn drop(&mut self) {
        // SAFETY: from `Hook::new`, with the type it was made of
        unsafe { (self.free)(self.owned) };
    }
}

/// How many parts the time of [`SuEdge::Growth`] is cut into.
const PARTS: usize = 8;

/// The shortest part, in milliseconds.
const MIN_PART: u64 = 1;

/// Bits of an entry of [`Growth::lows`] that hold units; the part's number is above them.
const SU_BITS: u32 = 24;

const SU_MASK: u64 = (1 << SU_BITS) - 1;

/// The lowest usage in each of the last [`PARTS`] parts of time.
struct Growth {
    start: Instant,
    /// Milliseconds in a part
    part: u64,
    /// (number of the part, lowest units seen in it); 0 when empty
    lows: [AtomicU64; PARTS],
    /// The units seen last: what usage was until now, for a part nothing was seen in before
    last: AtomicU64,
    /// Calls so far: of the threads that see the same growth one makes the call
    calls: AtomicUsize,
}

impl Growth {
    fn new(within: Duration, su: usize) -> Self {
        let part = u64::try_from(within.as_millis()).unwrap_or(u64::MAX) / PARTS as u64;
        Self { start: Instant::now(), part: part.max(MIN_PART), lows: Default::default(), last: AtomicU64::new(Self::units(su)), calls: AtomicUsize::new(0) }
    }

    fn units(su: usize) -> u64 {
        u64::try_from(su).unwrap_or(SU_MASK).min(SU_MASK)
    }

    /// The number of the part it is now. The first is past [`PARTS`], so that an empty entry (part 0) is always too old to count.
    fn now(&self) -> u64 {
        u64::try_from(self.start.elapsed().as_millis()).unwrap_or(u64::MAX) / self.part + PARTS as u64 + 1
    }

    fn low(&self, part: u64) -> &AtomicU64 {
        &self.lows[usize::try_from(part % PARTS as u64).expect("less than PARTS")]
    }

    fn restart(&self, su: usize) {
        for low in &self.lows {
            low.store(0, Ordering::Relaxed);
        }
        self.last.store(Self::units(su), Ordering::Relaxed);
    }

    fn sees(&self, su: usize, level: usize) -> bool {
        let calls = self.calls.load(Ordering::Acquire);
        let now = self.now();
        let units = Self::units(su);
        let seen = now << SU_BITS | self.last.swap(units, Ordering::Relaxed).min(units);
        // A part gone by gives way; within the same part the lower usage stays
        let low = self.low(now);
        let mut old = low.load(Ordering::Relaxed);
        while old >> SU_BITS < now || (old >> SU_BITS == now && seen < old) {
            match low.compare_exchange_weak(old, seen, Ordering::Relaxed, Ordering::Relaxed) {
                Ok(_) => break,
                Err(other) => old = other,
            }
        }
        let lows = self.lows.iter().map(|low| low.load(Ordering::Relaxed)).filter(|low| (low >> SU_BITS) + PARTS as u64 > now);
        let lowest = lows.map(|low| low & SU_MASK).min().unwrap_or(units);
        if units.saturating_sub(lowest) < Self::units(level) || self.calls.compare_exchange(calls, calls + 1, Ordering::AcqRel, Ordering::Relaxed).is_err() {
            return false;
        }
        self.restart(su);
        true
    }
}

/// Where a level is with its edge.
enum Progress {
    /// Whether usage was at the level or above when last seen
    Rising(AtomicBool),
    Falling(AtomicBool),
    Growth(Growth),
}

impl Progress {
    fn new(edge: SuEdge) -> Self {
        match edge {
            SuEdge::Rising => Self::Rising(AtomicBool::new(false)),
            SuEdge::Falling => Self::Falling(AtomicBool::new(false)),
            SuEdge::Growth { within } => Self::Growth(Growth::new(within, 0)),
        }
    }
}

/// One level of a watch, which waits for its edge apart from the others.
struct Level {
    /// Units; 0 when off
    su: AtomicUsize,
    progress: Progress,
}

impl Level {
    fn set(&self, su: Option<NonZeroUsize>, used: usize) {
        let su = su.map_or(0, NonZeroUsize::get);
        match &self.progress {
            Progress::Rising(above) => above.store(false, Ordering::Relaxed),
            Progress::Falling(above) => above.store(used >= su, Ordering::Relaxed),
            Progress::Growth(growth) => growth.restart(used),
        }
        self.su.store(su, Ordering::Release);
    }

    /// The level, if `used` units are what it waited for.
    fn sees(&self, used: usize) -> Option<usize> {
        let su = self.su.load(Ordering::Acquire);
        if su == 0 {
            return None;
        }
        let now = used >= su;
        let seen = match &self.progress {
            Progress::Rising(above) => !above.swap(now, Ordering::AcqRel) && now,
            Progress::Falling(above) => above.swap(now, Ordering::AcqRel) && !now,
            Progress::Growth(growth) => growth.sees(used, su),
        };
        seen.then_some(su)
    }
}

struct Watch<'heap> {
    measure: SuMeasure,
    levels: Box<[Level]>,
    hook: Hook<'heap>,
}

impl Watch<'_> {
    fn measured(&self, usage: SuUsage) -> usize {
        match self.measure {
            SuMeasure::Total => usage.total,
            SuMeasure::Effective => usage.effective,
        }
    }
}

/// A heap's account: what it takes, and who is told.
#[derive(Default)]
pub struct StorageUnits<'heap> {
    footprint: Footprint,
    /// None where a hook was taken away: the table keeps its numbers
    watches: FnTable<u32, Option<Watch<'heap>>>,
}

impl<'heap> StorageUnits<'heap> {
    pub fn footprint(&self) -> &Footprint {
        &self.footprint
    }

    /// Set the hook under `watch`, in place of the one there.
    pub fn watch(&mut self, watch: u32, trigger: SuTrigger, levels: &[NonZeroUsize], hook: impl Fn(&SuEvent) + Send + Sync + 'heap, blocks: usize) {
        let levels = levels.iter().map(|_| Level { su: AtomicUsize::new(0), progress: Progress::new(trigger.edge) }).zip(levels);
        let mut entry = Watch { measure: trigger.measure, levels: Box::default(), hook: Hook::new(hook) };
        let used = entry.measured(self.footprint.usage(blocks));
        entry.levels = levels
            .map(|(level, &su)| {
                level.set(Some(su), used);
                level
            })
            .collect();
        self.watches.insert(watch, Some(entry));
    }

    /// Take the hook under `watch` away and drop it; false when there is none.
    pub fn unwatch(&mut self, watch: u32) -> bool {
        let mut found = false;
        self.watches.update(&watch, |entry| found = entry.take().is_some());
        found
    }

    /// Move one level of the hook under `watch`, or turn it off; false when there is no such hook or level.
    pub fn set_level(&self, watch: u32, level: usize, su: Option<NonZeroUsize>, blocks: usize) -> bool {
        let Some(Some(entry)) = self.watches.get(&watch) else { return false };
        let level = entry.levels.get(level);
        if let Some(level) = level {
            level.set(su, entry.measured(self.footprint.usage(blocks)));
        }
        level.is_some()
    }

    /// Look at the usage, with `blocks` blocks held, and call the hooks that waited for it.
    pub fn observe(&self, blocks: usize) {
        if self.watches.is_empty() {
            return;
        }
        let usage = self.footprint.usage(blocks);
        for (_, &watch, entry) in self.watches.iter() {
            let Some(entry) = entry else { continue };
            let used = entry.measured(usage);
            for (level, at) in entry.levels.iter().enumerate() {
                if let Some(su) = at.sees(used) {
                    entry.hook.call(&SuEvent { watch, level, su, usage });
                }
            }
        }
    }
}
