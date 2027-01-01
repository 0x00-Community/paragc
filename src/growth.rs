//! How fast usage grows, for [`crate::SuEdge::Growth`]. It takes a clock, so it is there with `std` only.
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use core::time::Duration;
use std::time::Instant;

/// How many parts the time of [`crate::SuEdge::Growth`] is cut into.
const PARTS: usize = 8;

/// The shortest part, in milliseconds.
const MIN_PART: u64 = 1;

/// Bits of an entry of [`Growth::lows`] that hold units; the part's number is above them.
const SU_BITS: u32 = 24;

const SU_MASK: u64 = (1 << SU_BITS) - 1;

/// The lowest usage in each of the last [`PARTS`] parts of time.
pub struct Growth {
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
    pub fn new(within: Duration, su: usize) -> Self {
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

    pub fn restart(&self, su: usize) {
        for low in &self.lows {
            low.store(0, Ordering::Relaxed);
        }
        self.last.store(Self::units(su), Ordering::Relaxed);
    }

    pub fn sees(&self, su: usize, level: usize) -> bool {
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
