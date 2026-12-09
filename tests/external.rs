//! Bytes objects own outside the heap: charged, they count in `used`, against the limit and towards the next collection, and dropping the charge gives them back.
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use paragc::{ExternalCharge, Heap, ScopeGlobal, Trace, Tracer, brand};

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
    Heap::new(THREADS, |mut heap| {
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
    Heap::new(THREADS, |mut heap| {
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
    Heap::new(THREADS, |mut heap| {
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
fn charged_bytes_cross_the_limit() {
    Heap::new(THREADS, |mut heap| {
        let calls = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&calls);
        heap.on_limit(move || _ = seen.fetch_add(1, Ordering::Relaxed));
        heap.set_limit(Some(heap.used() + 32 * MIB));
        let kept: Vec<ScopeGlobal<'_, '_, BufferB>> = heap.scope(|s| (0..5).map(|_| s.global(buffer(s, 8 * MIB))).collect());
        assert_eq!(calls.load(Ordering::Relaxed), 1, "the charge past the limit called the hook");
        drop(kept);
    });
}

#[test]
fn a_charge_outlives_its_heap_and_knows_its_heap() {
    let charge = Heap::new(THREADS, |heap| {
        let charge = heap.charge_external(MIB);
        assert!(heap.is_charged(&charge));
        Heap::new(THREADS, |other| assert!(!other.is_charged(&charge)));
        charge
    });
    assert_eq!(charge.bytes(), MIB);
    drop(charge);
}

#[test]
fn bytes_taken_since_the_last_collection_bound_the_new_garbage() {
    Heap::new(THREADS, |mut heap| {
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
    Heap::new(THREADS, |mut heap| {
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
    Heap::new(THREADS, |mut heap| {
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
#[should_panic(expected = "charges of two heaps cannot be merged")]
fn charges_of_two_heaps_do_not_merge() {
    let other = Heap::new(THREADS, |mut heap| heap.scope(|s| s.charge_external(MIB)));
    Heap::new(THREADS, |mut heap| heap.scope(|s| s.charge_external(MIB).merge(other)));
}
