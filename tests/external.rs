//! Bytes objects own outside the heap: charged, they count in `used` and towards the next collection, and dropping the charge gives them back.
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use paragc::{ExternalCharge, Heap, ScopeGlobal, SuEdge, SuMeasure, SuTrigger, Trace, Tracer, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const MIB: usize = 1 << 20;

/// An object holding a buffer outside the heap, charged to the heap it lives in.
struct Buffer {
    #[expect(dead_code, reason = "the bytes only take room")]
    bytes: Vec<u8>,
    #[expect(dead_code, reason = "dropped with the object")]
    charge: ExternalCharge,
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Buffer {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(BufferB = for<'heap, 'scope> Buffer);

fn buffer<'heap, 's>(s: &'s paragc::Scope<'heap, '_>, len: usize) -> paragc::ScopeLocal<'heap, 's, Buffer> {
    s.alloc(Buffer { bytes: vec![0; len], charge: s.charge_external(len) })
}

#[test]
fn charged_bytes_count_in_used_until_the_object_dies() {
    Heap::numbered(THREADS, 1, |mut heap| {
        let base = heap.used();
        let kept: ScopeGlobal<'_, '_, BufferB> = heap.scope(|s| {
            _ = buffer(s, 3 * MIB);
            s.global(buffer(s, 5 * MIB))
        });
        assert!(heap.used() >= base + 8 * MIB, "both buffers count: {}", heap.used());
        assert_eq!(heap.external(), 8 * MIB);
        heap.collect();
        assert_eq!(heap.external(), 5 * MIB, "the dead buffer's bytes are given back when it is finalized");
        drop(kept);
        heap.collect();
        assert_eq!(heap.external(), 0);
        assert_eq!(heap.stats().external, 0);
    });
}

#[test]
fn charged_bytes_make_a_collection_due() {
    Heap::numbered(THREADS, 2, |mut heap| {
        let asked = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&asked);
        heap.on_collect_needed(move || _ = seen.fetch_add(1, Ordering::Relaxed));
        let mut collections = 0;
        for _ in 0..64 {
            heap.scope(|s| _ = buffer(s, 4 * MIB));
            if heap.collect_if_needed() {
                collections += 1;
            }
            assert!(heap.external() <= 16 * MIB, "discarded buffers do not pile up: {}", heap.external());
        }
        assert!(collections >= 8, "256 MiB of discarded buffers and almost nothing else made {collections} collections due");
        assert!(asked.load(Ordering::Relaxed) >= 8, "the hook heard of them");
    });
}

#[test]
fn surviving_charged_bytes_raise_the_threshold() {
    Heap::numbered(THREADS, 3, |mut heap| {
        let kept: Vec<ScopeGlobal<'_, '_, BufferB>> = heap.scope(|s| (0..16).map(|_| s.global(buffer(s, 8 * MIB))).collect());
        heap.collect();
        assert!(heap.collect_threshold() >= 2 * 128 * MIB, "128 MiB kept outside the heap is live too: {}", heap.collect_threshold());
        let before = heap.stats().collections;
        for _ in 0..16 {
            heap.scope(|s| _ = buffer(s, MIB));
            heap.collect_if_needed();
        }
        assert_eq!(heap.stats().collections, before, "16 MiB of churn beside 128 MiB kept does not collect");
        drop(kept);
    });
}

#[test]
fn a_charge_outlives_its_heap_and_knows_its_heap() {
    let charge = Heap::numbered(THREADS, 4, |heap| {
        let charge = heap.charge_external(MIB);
        assert!(heap.is_charged(&charge));
        Heap::numbered(THREADS, 5, |other| assert!(!other.is_charged(&charge)));
        charge
    });
    assert_eq!(charge.bytes(), MIB);
    drop(charge);
}

#[test]
fn bytes_taken_since_the_last_collection_bound_the_new_garbage() {
    Heap::numbered(THREADS, 6, |mut heap| {
        heap.collect();
        heap.scope(|s| {
            assert!(s.taken_since_collection() < MIB, "little is taken right after a collection: {}", s.taken_since_collection());
            _ = buffer(s, 7 * MIB);
            assert!(s.taken_since_collection() >= 7 * MIB, "a charge counts as taken: {}", s.taken_since_collection());
        });
        heap.collect();
        assert!(heap.scope(|s| s.taken_since_collection()) < MIB, "a collection starts the count again");
    });
}

#[test]
fn a_scope_sees_the_charged_bytes() {
    Heap::numbered(THREADS, 7, |mut heap| {
        heap.scope(|s| {
            let charge = s.charge_external(3 * MIB);
            assert_eq!(s.external(), 3 * MIB);
            drop(charge);
            assert_eq!(s.external(), 0);
        });
    });
}

#[test]
fn a_charge_grows_by_merging_and_shrinks_by_releasing() {
    Heap::numbered(THREADS, 8, |mut heap| {
        let mut charge = heap.scope(|s| s.charge_external(4 * MIB));
        let more = heap.scope(|s| s.charge_external(2 * MIB));
        charge.merge(more);
        assert_eq!((charge.bytes(), heap.external()), (6 * MIB, 6 * MIB));
        charge.release(5 * MIB);
        assert_eq!((charge.bytes(), heap.external()), (MIB, MIB));
        charge.release(9 * MIB);
        assert_eq!((charge.bytes(), heap.external()), (0, 0));
        drop(charge);
        assert_eq!(heap.external(), 0);
    });
}

#[test]
#[should_panic(expected = "charges of two heaps or two kinds cannot be merged")]
fn charges_of_two_heaps_do_not_merge() {
    let other = Heap::numbered(THREADS, 9, |mut heap| heap.scope(|s| s.charge_external(MIB)));
    Heap::numbered(THREADS, 10, |mut heap| heap.scope(|s| s.charge_external(MIB).merge(other)));
}

/// An object with code outside the heap.
fn code<'heap, 's>(s: &'s paragc::Scope<'heap, '_>, len: usize) -> paragc::ScopeLocal<'heap, 's, Buffer> {
    s.alloc(Buffer { bytes: vec![0; len], charge: s.charge_held(len) })
}

#[test]
fn held_bytes_count_in_what_the_heap_takes_but_not_among_the_buffers() {
    Heap::numbered(THREADS, 11, |mut heap| {
        heap.collect();
        let (used, effective) = (heap.used(), heap.effective());
        let kept: ScopeGlobal<'_, '_, BufferB> = heap.scope(|s| {
            _ = code(s, 3 * MIB);
            _ = buffer(s, 2 * MIB);
            s.global(code(s, 5 * MIB))
        });
        assert_eq!(heap.external(), 2 * MIB, "the buffer alone");
        assert!(heap.used() >= used + 10 * MIB && heap.effective() >= effective + 10 * MIB, "all three: {} {}", heap.used(), heap.effective());
        heap.collect();
        assert_eq!(heap.external(), 0);
        assert!((5 * MIB..6 * MIB).contains(&(heap.effective() - effective)), "the code that died is given back: {}", heap.effective() - effective);
        drop(kept);
        heap.collect();
        assert!(heap.effective() <= effective, "and the rest: {} after {effective}", heap.effective());
    });
}

#[test]
fn held_and_external_bytes_reach_a_level_together() {
    for (held, external, reached) in [(9, 0, true), (0, 9, true), (5, 4, true), (4, 3, false)] {
        Heap::numbered(THREADS, 12, |mut heap| {
            let calls = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&calls);
            let level = NonZeroUsize::new(8 * MIB / paragc::BYTES_PER_SU).unwrap();
            heap.watch_su(0, SuTrigger { measure: SuMeasure::Effective, edge: SuEdge::Rising }, &[level], move |_| _ = seen.fetch_add(1, Ordering::Relaxed));
            let _charges = [heap.charge_held(held * MIB), heap.charge_external(external * MIB)];
            assert_eq!(calls.load(Ordering::Relaxed), usize::from(reached), "{held} MiB held, {external} MiB external");
        });
    }
}

#[test]
fn held_bytes_make_a_collection_due_and_raise_the_threshold_when_they_survive() {
    Heap::numbered(THREADS, 13, |mut heap| {
        for _ in 0..64 {
            heap.scope(|s| _ = code(s, 4 * MIB));
            heap.collect_if_needed();
            assert!(heap.effective() <= 16 * MIB, "discarded code does not pile up: {}", heap.effective());
        }
        let kept: Vec<ScopeGlobal<'_, '_, BufferB>> = heap.scope(|s| (0..16).map(|_| s.global(code(s, 8 * MIB))).collect());
        heap.collect();
        assert!(heap.collect_threshold() >= 2 * 128 * MIB, "128 MiB of code is live too: {}", heap.collect_threshold());
        drop(kept);
    });
}

#[test]
fn held_and_external_bytes_are_told_apart() {
    Heap::numbered(THREADS, 16, |mut heap| {
        let held = heap.charge_held(3 * MIB);
        let _external = heap.charge_external(MIB);
        assert_eq!((heap.held(), heap.external()), (3 * MIB, MIB));
        assert_eq!((heap.stats().held, heap.stats().external), (3 * MIB, MIB));
        heap.scope(|s| {
            assert_eq!(s.held(), 3 * MIB);
            drop(held);
            assert_eq!(s.held(), 0);
        });
    });
}

/// Memory made where the heap is not at hand, as on another thread.
#[test]
fn a_charge_grows_without_the_heap() {
    Heap::numbered(THREADS, 14, |heap| {
        let base = heap.effective();
        for held in [true, false] {
            let (mut charge, external) = if held { (heap.charge_held(MIB), 0) } else { (heap.charge_external(MIB), 3 * MIB) };
            std::thread::scope(|t| _ = t.spawn(|| charge.grow(2 * MIB)));
            assert_eq!((charge.bytes(), heap.effective() - base, heap.external()), (3 * MIB, 3 * MIB, external));
            assert!(heap.is_charged(&charge));
            charge.release(MIB);
            assert_eq!(heap.effective() - base, 2 * MIB);
            drop(charge);
            assert_eq!(heap.effective(), base);
        }
    });
}

#[test]
#[should_panic(expected = "charges of two heaps or two kinds cannot be merged")]
fn a_held_and_an_external_charge_do_not_merge() {
    Heap::numbered(THREADS, 15, |heap| heap.charge_held(MIB).merge(heap.charge_external(MIB)));
}
