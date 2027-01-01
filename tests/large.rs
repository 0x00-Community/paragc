//! Objects too large for the heap are refused before anything is taken: no memory, no registration, no counts.
use std::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};

use paragc::{AllocError, Heap, Trace, Tracer, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const MIB: usize = 1 << 20;

struct Text(#[expect(dead_code, reason = "the length only takes room")] usize);

// SAFETY: no pointers
unsafe impl Trace for Text {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(TextB = for<'heap, 'scope> Text);

#[test]
fn the_infallible_tail_panics_before_taking_anything() {
    Heap::numbered(THREADS, 1, |mut heap| {
        let (used, large) = (heap.used(), heap.stats().large);
        let panicked = catch_unwind(AssertUnwindSafe(|| heap.scope(|s| _ = s.alloc_tail(Text(1 << 40), 1 << 40, |_| unreachable!("never filled")))));
        assert!(panicked.is_err(), "a 1 TiB object is refused");
        assert_eq!((heap.used(), heap.stats().large), (used, large), "nothing was taken or registered");
        heap.collect();
        heap.collect();
        assert_eq!(heap.used(), used);
    });
}

#[test]
fn a_tail_past_the_largest_object_is_refused_with_an_error() {
    Heap::numbered(THREADS, 2, |mut heap| {
        let (used, large) = (heap.used(), heap.stats().large);
        heap.scope(|s| {
            let past = paragc::MAX_OBJECT;
            match s.try_alloc_tail(Text(past), past, |_| unreachable!("never filled")) {
                Err(AllocError::TooLarge { bytes }) => assert!(bytes > paragc::MAX_OBJECT),
                other => panic!("{:?}", other.map(|_| ())),
            }
            match s.try_alloc_handle_tail(Text(usize::MAX), usize::MAX - 8, |_| unreachable!("never filled")) {
                Err(AllocError::TooLarge { bytes }) => assert_eq!(bytes, usize::MAX, "the size does not fit a word"),
                other => panic!("{:?}", other.map(|_| ())),
            }
        });
        assert_eq!((heap.used(), heap.stats().large, heap.stats().allocated), (used, large, 0), "nothing was taken, registered or counted");
        heap.collect();
    });
}

#[test]
fn a_large_tail_below_the_largest_object_is_allocated_and_freed() {
    Heap::numbered(THREADS, 3, |mut heap| {
        let used = heap.used();
        heap.scope(|s| {
            let tail = 2 * MIB;
            let gc = s.try_alloc_tail(Text(tail), tail, |t| t.iter_mut().for_each(|b| _ = b.write(7))).expect("2 MiB fits one object");
            // SAFETY: the tail follows the value and was filled
            let last = unsafe { *gc.as_ptr().add(1).cast::<u8>().add(tail - 1) };
            assert_eq!(last, 7);
        });
        assert!(heap.used() >= used + 2 * MIB);
        heap.collect();
        heap.collect();
        assert_eq!(heap.used(), used, "the dead large object is given back");
    });
}

#[test]
fn objects_past_128_mib_are_large_objects_of_their_own() {
    Heap::numbered(THREADS, 4, |mut heap| {
        let used = heap.used();
        let tail = 200 * MIB + 3;
        let kept = heap.scope(|s| {
            let gc = s.try_alloc_tail(Text(tail), tail, |t| {
                t[0].write(1);
                t[tail - 1].write(9);
            });
            let gc = gc.expect("200 MiB is below the largest object");
            s.global::<TextB>(gc)
        });
        let held = heap.used() - used;
        assert!((tail..tail + 64 * 1024).contains(&held), "the heap holds the object once, in whole blocks: {held}");
        heap.collect();
        heap.scope(|s| {
            let gc = s.scope_in(&kept);
            // SAFETY: the tail follows the value and its ends were written
            let ends = unsafe { (*gc.as_ptr().add(1).cast::<u8>(), *gc.as_ptr().add(1).cast::<u8>().add(tail - 1)) };
            assert_eq!(ends, (1, 9), "the object survived a collection whole");
        });
        drop(kept);
        heap.collect();
        heap.collect();
        assert_eq!(heap.used(), used, "the dead object is given back");
    });
}
