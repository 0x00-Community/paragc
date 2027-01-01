//! What a host that limits a heap goes by. It collects at its next safe point once a hook told it that usage passed the limit, and judges what is left. However
//! long no collection could run before, garbage must not count against the limit, and what is alive must.
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use paragc::{BYTES_PER_SU, ExternalCharge, Heap, Scope, ScopeGlobal, SuEdge, SuMeasure, SuTrigger, Trace, Tracer, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const MIB: usize = 1 << 20;
const LIMIT: usize = 32 * MIB;
/// The limit in storage units
const LIMIT_SU: usize = LIMIT / BYTES_PER_SU;
/// Object sizes: many to a line, and few to a block
const SIZES: [usize; 2] = [64, 8000];

struct Bytes;

// SAFETY: no pointers
unsafe impl Trace for Bytes {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(BytesB = for<'heap, 'scope> Bytes);

type Kept<'heap> = Vec<ScopeGlobal<'heap, 'heap, BytesB>>;

/// Objects of `size` bytes, `bytes` in all, of which one in `keep` lives on (none when 0).
fn make<'heap>(s: &Scope<'heap, '_>, bytes: usize, size: usize, keep: usize) -> Kept<'heap> {
    let mut kept = Vec::new();
    for i in 0..bytes / size {
        let object = s.alloc_tail(Bytes, size, |t| t.fill(MaybeUninit::new(0)));
        if keep > 0 && i.is_multiple_of(keep) {
            kept.push(s.global(object));
        }
    }
    kept
}

/// What a host does: a hook that rings when usage reaches the limit, a collection when it rang, and then the verdict on what is left.
struct Host {
    rang: Arc<AtomicBool>,
}

impl Host {
    fn limit(heap: &mut Heap<'_>) -> Self {
        let rang = Arc::new(AtomicBool::new(false));
        let seen = Arc::clone(&rang);
        let level = NonZeroUsize::new(LIMIT_SU).unwrap();
        heap.watch_su(0, SuTrigger { measure: SuMeasure::Effective, edge: SuEdge::Rising }, &[level], move |_| seen.store(true, Ordering::Relaxed));
        Self { rang }
    }

    /// At a safe point: whether the heap is over its limit.
    fn stops(&self, heap: &mut Heap<'_>) -> bool {
        self.rang.swap(false, Ordering::Relaxed) && {
            heap.collect();
            heap.su_current().effective >= LIMIT_SU
        }
    }
}

#[test]
fn garbage_made_while_no_collection_could_run_is_not_over_the_limit() {
    for size in SIZES {
        for keep in [0, 64] {
            Heap::numbered(THREADS, 1, |mut heap| {
                let host = Host::limit(&mut heap);
                for round in 0..3 {
                    let _kept = heap.scope(|s| make(s, LIMIT / 2 * 3, size, keep));
                    assert!(host.rang.load(Ordering::Relaxed), "size {size}, keep {keep}, round {round}: the hook tells that usage passed the limit");
                    assert!(!host.stops(&mut heap), "size {size}, keep {keep}, round {round}: {:?}", heap.su_current());
                }
            });
        }
    }
}

#[test]
fn what_is_alive_past_the_limit_is_over_it() {
    for size in SIZES {
        Heap::numbered(THREADS, 2, |mut heap| {
            let host = Host::limit(&mut heap);
            let kept = heap.scope(|s| make(s, LIMIT / 2 * 3, size, 1));
            assert!(host.stops(&mut heap), "size {size}: {:?}", heap.su_current());
            drop(kept);
            heap.collect();
            assert!(heap.su_current().effective < LIMIT_SU, "size {size}: below again once it is dropped");
            let _kept = heap.scope(|s| make(s, LIMIT / 2, size, 1));
            assert!(!host.stops(&mut heap), "size {size}: half the limit is under it");
        });
    }
}

/// The blocks of a round are kept for the next, which mostly takes as many; so the total is no measure to stop a program by.
#[test]
fn the_total_keeps_the_blocks_of_the_last_round() {
    for size in SIZES {
        for shrink in [false, true] {
            Heap::numbered(THREADS, 3, |mut heap| {
                heap.scope(|s| make(s, 2 * LIMIT, size, 0));
                heap.collect();
                let used = heap.su_current();
                assert!(used.total > LIMIT_SU && used.effective <= 1, "size {size}: {used:?}");
                if shrink {
                    heap.shrink();
                } else {
                    heap.collect();
                }
                assert!(heap.su_current().total <= LIMIT_SU / 8, "size {size}, shrink {shrink}: a round that took nothing gives them back, and so does shrink");
            });
        }
    }
}

/// One live object holds a whole block. Only blocks an earlier collection swept are compacted, so the total follows after a second collection; the effective
/// measure is right after the first.
#[test]
fn live_objects_strewn_over_many_blocks_take_a_second_collection_to_compact() {
    Heap::numbered(THREADS, 4, |mut heap| {
        let kept = heap.scope(|s| make(s, LIMIT, SIZES[0], 512));
        heap.collect();
        let first = heap.su_current();
        assert!(first.effective <= 2, "{first:?}: {} objects are alive", kept.len());
        heap.collect();
        let second = heap.su_current();
        assert!(second.total * 4 < first.total, "{first:?}, then {second:?}");
        assert_eq!(second.effective, first.effective);
    });
}

#[test]
fn a_collection_does_not_make_the_next_one_due() {
    Heap::numbered(THREADS, 5, |mut heap| {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        heap.on_collect_needed(move || _ = seen.fetch_add(1, Ordering::Relaxed));
        let _kept = heap.scope(|s| make(s, LIMIT, SIZES[0], 2));
        let _charge = heap.charge_external(LIMIT);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        for _ in 0..8 {
            heap.collect();
            assert_eq!(heap.taken_since_collection(), 0);
            assert!(!heap.collect_if_needed(), "nothing was made since");
        }
        assert_eq!(calls.load(Ordering::Relaxed), 1, "no collection asked for another");
    });
}

#[test]
fn a_heap_that_stays_as_it_is_is_seldom_collected() {
    const ROUNDS: usize = 256;
    Heap::numbered(THREADS, 6, |mut heap| {
        let _kept = heap.scope(|s| make(s, LIMIT, SIZES[0], 1));
        heap.collect();
        let collected = (0..ROUNDS).filter(|_| {
            heap.scope(|s| make(s, MIB, SIZES[0], 0));
            heap.collect_if_needed()
        });
        let collected = collected.count();
        assert!((1..=ROUNDS * MIB / LIMIT).contains(&collected), "{collected} collections for {ROUNDS} MiB of garbage beside 32 MiB alive");
    });
}

struct Buffer(#[expect(dead_code, reason = "given back with the object")] ExternalCharge);

// SAFETY: no pointers
unsafe impl Trace for Buffer {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(BufferB = for<'heap, 'scope> Buffer);

/// A buffer of `bytes`, refused when it does not fit beside what is there.
fn buffer<'heap>(heap: &mut Heap<'heap>, bytes: usize) -> Option<ScopeGlobal<'heap, 'heap, BufferB>> {
    (heap.effective() + bytes <= LIMIT).then(|| heap.scope(|s| s.global(s.alloc(Buffer(s.charge_external(bytes))))))
}

#[test]
fn a_buffer_refused_for_dropped_ones_fits_after_a_collection_and_for_live_ones_does_not() {
    Heap::numbered(THREADS, 7, |mut heap| {
        let mut live: Vec<_> = (0..3).map(|_| buffer(&mut heap, LIMIT / 4).expect("there is room")).collect();
        assert!(buffer(&mut heap, LIMIT / 2).is_none(), "three quarters are taken");
        heap.collect();
        assert!(buffer(&mut heap, LIMIT / 2).is_none(), "and are alive");
        live.truncate(1);
        assert!(buffer(&mut heap, LIMIT / 2).is_none(), "dropped buffers count until they are collected");
        heap.collect();
        assert!(buffer(&mut heap, LIMIT / 2).is_some(), "their room is there again");
        assert_eq!(heap.external(), LIMIT / 4 * 3);
    });
}

#[test]
fn one_step_far_past_the_limit_is_told_at_once() {
    Heap::numbered(THREADS, 8, |mut heap| {
        let host = Host::limit(&mut heap);
        let charge = heap.charge_external(8 * LIMIT);
        assert!(host.rang.swap(false, Ordering::Relaxed), "bytes charged");
        drop(charge);
        heap.collect();
        heap.scope(|s| {
            let _ = s.alloc_tail(Bytes, 2 * LIMIT, |t| _ = t[0].write(0));
            assert!(host.rang.load(Ordering::Relaxed), "a large object, before the scope ends");
        });
        assert!(!host.stops(&mut heap), "it was garbage");
    });
}
