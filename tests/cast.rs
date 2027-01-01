//! An object reached through a slot of another type: the collector goes by what the slot's type says of edges, so a type that says there are none must not stand for one with some.
use std::num::NonZeroUsize;

use paragc::{Heap, ScopeLocal, Slot, Trace, Tracer, brand};

/// What the objects here start with. It says itself that there may be edges behind it.
#[repr(C, align(8))]
struct Head(u8);

// SAFETY: none in the tag itself; `NO_EDGES` stays false for what follows it
unsafe impl Trace for Head {
    fn trace(&self, _: &mut Tracer<'_>) {}

    fn relocate(&mut self, _: &mut Tracer<'_>) {}
}

/// The same with the mistake: derived, it has no edges.
#[derive(Trace)]
#[repr(C, align(8))]
struct Leaf(u8);

#[derive(Trace)]
#[repr(C)]
struct Full<'heap, 'scope> {
    head: Head,
    next: Slot<'heap, 'scope, u64>,
}

#[derive(Trace)]
struct Root<'heap, 'scope, H: Trace> {
    to: Slot<'heap, 'scope, H>,
}

brand!(Good = for<'heap, 'scope> Root<'heap, 'scope, Head>);
brand!(Bad = for<'heap, 'scope> Root<'heap, 'scope, Leaf>);

#[test]
fn what_is_behind_a_head_stays_alive() {
    Heap::numbered(NonZeroUsize::MIN, 1, |mut heap| {
        let root = heap.scope(|s| {
            let full = s.alloc(Full { head: Head(3), next: s.alloc(77).into() });
            // SAFETY: a `Full` starts with a `Head`
            s.global::<Good>(s.alloc(Root { to: unsafe { full.cast::<Head>() }.into() }))
        });
        for round in 0..6 {
            if round % 2 == 0 {
                heap.collect();
            } else {
                heap.collect_young();
            }
            heap.scope(|s| {
                (0..1000).for_each(|i| _ = s.alloc(i));
                let head = s.scope_in(&root).to.get().expect("a head");
                // SAFETY: it was made as one
                let full: ScopeLocal<'_, '_, Full<'_, '_>> = unsafe { head.cast() };
                assert_eq!((full.head.0, full.next.get().map(|n| *n.get())), (3, Some(77)), "round {round}");
            });
        }
    });
}

/// `from_raw` takes any type: with debug assertions the collection finds that the object is another one than the slot says.
#[test]
#[cfg_attr(not(debug_assertions), ignore = "checked with debug assertions only")]
fn a_slot_that_hides_edges_is_found() {
    for young in [false, true] {
        let found = std::panic::catch_unwind(|| {
            Heap::numbered(NonZeroUsize::MIN, 2, |mut heap| {
                let _root = heap.scope(|s| {
                    let full = s.alloc(Full { head: Head(3), next: s.alloc(77).into() });
                    // SAFETY: it starts with a byte; that its edges are hidden is what is tested
                    s.global::<Bad>(s.alloc(Root { to: unsafe { ScopeLocal::<Leaf>::from_raw(full.as_ptr().cast()) }.into() }))
                });
                if young {
                    heap.collect_young();
                } else {
                    heap.collect();
                }
            });
        });
        let why = found.expect_err("the collection went on");
        let why = why.downcast_ref::<String>().map_or("", String::as_str);
        assert!(why.contains("NO_EDGES leads to a") && why.contains("Full"), "young {young}: {why}");
    }
}
