//! What a [`Heap`] remembers of a collection that a destructor's panic went through.
use core::num::NonZeroUsize;
use std::panic::{AssertUnwindSafe, catch_unwind};

use super::Heap;
use crate::{Trace, Tracer};

struct Dud;

impl Drop for Dud {
    fn drop(&mut self) {
        panic!("a dud");
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Dud {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

/// How it was asked for is forgotten all the same: the next one, asked for by hand, is not taken for an automatic or a shrinking one.
#[test]
fn a_panic_does_not_leave_a_collection_marked_as_automatic_or_shrinking() {
    Heap::new(NonZeroUsize::MIN, |mut heap| {
        heap.set_collect_threshold(Some(NonZeroUsize::MIN));
        for shrink in [false, true] {
            heap.scope_shared(|s| _ = s.alloc(Dud));
            let blown = catch_unwind(AssertUnwindSafe(|| if shrink { heap.shrink() } else { assert!(heap.collect_if_needed()) }));
            assert_eq!(blown.err().and_then(|e| e.downcast_ref::<&str>().copied()), Some("a dud"));
            assert!(!heap.automatic && !*heap.shrinking.get_mut());
        }
    });
}
