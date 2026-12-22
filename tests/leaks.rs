//! What is made and dropped again and again leaves nothing behind: both measures return to where they were, and every object is finalized once.
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use paragc::{ExternalCharge, Far, GroupMember, Handle, Heap, Scope, ScopeGlobal, ScopeLocal, Slot, SuUsage, Trace, Tracer, Weak, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(if cfg!(miri) { 2 } else { 4 }).unwrap();
const ROUNDS: usize = if cfg!(miri) { 3 } else { 40 };
const PER_ROUND: usize = if cfg!(miri) { 20 } else { 5_000 };

/// Counts the objects made and finalized.
#[derive(Clone, Default)]
struct Count {
    made: Arc<AtomicUsize>,
    dead: Arc<AtomicUsize>,
}

impl Count {
    fn tag(&self) -> Tag {
        self.made.fetch_add(1, Ordering::Relaxed);
        Tag(Arc::clone(&self.dead))
    }

    fn alive(&self) -> usize {
        self.made.load(Ordering::Relaxed).checked_sub(self.dead.load(Ordering::Relaxed)).expect("no object is finalized twice")
    }
}

struct Tag(Arc<AtomicUsize>);

impl Drop for Tag {
    fn drop(&mut self) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Tag {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

struct Charge(#[expect(dead_code, reason = "given back with the object")] Option<ExternalCharge>);

// SAFETY: no pointers into the heap
unsafe impl Trace for Charge {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

#[derive(Trace)]
struct Node<'heap, 'scope> {
    tag: Tag,
    charge: Charge,
    next: Slot<'heap, 'scope, Node<'heap, 'scope>>,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

fn node<'heap, 's>(s: &'s Scope<'heap, '_>, count: &Count) -> ScopeLocal<'heap, 's, Node<'heap, 's>> {
    s.alloc(Node { tag: count.tag(), charge: Charge(None), next: None.into() })
}

/// Runs `round` again and again and checks after each that a full collection leaves the heap as `round` found it.
fn returns_to_its_baseline(mut round: impl for<'heap> FnMut(&mut Heap<'heap>, &Count)) {
    let count = Count::default();
    Heap::new(THREADS, |mut heap| {
        for i in 0..ROUNDS {
            round(&mut heap, &count);
            heap.shrink();
            assert_eq!(count.alive(), 0, "round {i}: objects never finalized");
            assert_eq!((heap.effective(), heap.external()), (0, 0), "round {i}");
            assert_eq!(heap.su_current(), SuUsage::default(), "round {i}: blocks nothing lives in");
        }
    });
}

#[test]
fn objects() {
    returns_to_its_baseline(|heap, count| {
        heap.scope(|s| {
            for _ in 0..PER_ROUND {
                let _ = node(s, count);
            }
        });
    });
}

#[test]
fn rings() {
    returns_to_its_baseline(|heap, count| {
        let roots: Vec<ScopeGlobal<'_, '_, NodeB>> = heap.scope(|s| {
            let ring = |len: usize| {
                let first = node(s, count);
                let last = (1..len).fold(first, |last, _| {
                    let next = node(s, count);
                    last.next.set(s, Some(next));
                    next
                });
                last.next.set(s, Some(first));
                s.global(first)
            };
            (1..PER_ROUND / 8).map(|i| ring(i % 15 + 1)).collect()
        });
        heap.collect();
        assert!(count.alive() > 0, "a rooted ring lives");
        drop(roots);
    });
}

#[test]
fn large_objects() {
    returns_to_its_baseline(|heap, count| {
        heap.scope(|s| {
            for size in [20 << 10, 100 << 10, 1 << 20, 9 << 20] {
                let _ = s.alloc_tail(Node { tag: count.tag(), charge: Charge(None), next: None.into() }, size, |t| t.fill(MaybeUninit::new(1)));
            }
        });
    });
}

#[test]
fn bytes_outside_the_heap() {
    returns_to_its_baseline(|heap, count| {
        heap.scope(|s| {
            for i in 0..PER_ROUND {
                let mut charge = s.charge_external(i + 1);
                charge.merge(s.charge_external(i));
                charge.release(i / 2);
                let _ = s.alloc(Node { tag: count.tag(), charge: Charge(Some(charge)), next: None.into() });
            }
        });
        assert!(heap.external() > 0);
    });
}

#[test]
fn weak_references_and_handles() {
    returns_to_its_baseline(|heap, count| {
        let weak: Vec<Weak<'_, NodeB>> = heap.scope(|s| {
            let handles: Vec<Handle<'_, '_, Node<'_, '_>>> = (0..PER_ROUND / 2).map(|_| s.alloc_handle(Node { tag: count.tag(), charge: Charge(None), next: None.into() })).collect();
            assert!(handles.iter().all(|h| h.next.get().is_none()));
            (0..PER_ROUND / 2).map(|_| s.weak::<NodeB>(node(s, count))).collect()
        });
        heap.collect();
        heap.scope(|s| assert!(weak.iter().all(|w| s.upgrade(w).is_none()), "a weak reference keeps nothing alive"));
    });
}

#[test]
fn young_and_concurrent_collections() {
    returns_to_its_baseline(|heap, count| {
        let old: ScopeGlobal<'_, '_, NodeB> = heap.scope(|s| s.global(node(s, count)));
        for _ in 0..4 {
            heap.scope(|s| {
                let old = s.scope_in(&old);
                for _ in 0..PER_ROUND / 4 {
                    old.next.set(s, Some(node(s, count)));
                }
            });
            heap.collect_young();
        }
        assert!(heap.mark_concurrently());
        drop(old);
        heap.collect();
        assert_eq!(count.alive(), 2, "what a root held when marking began stays for that round, and goes with the next");
    });
}

#[test]
fn threads() {
    returns_to_its_baseline(|heap, count| {
        let shared = &*heap;
        thread::scope(|t| {
            for _ in 0..4 {
                t.spawn(|| {
                    shared.scope_shared(|s| {
                        for _ in 0..PER_ROUND / 4 {
                            let pair = node(s, count);
                            pair.next.set(s, Some(node(s, count)));
                        }
                    });
                });
            }
        });
    });
}

#[derive(Trace)]
struct Hop<'heap, 'scope> {
    tag: Tag,
    far: Option<Far<'heap, 'scope, NodeB>>,
}

brand!(HopB = for<'heap, 'scope> Hop<'heap, 'scope>);

#[test]
fn references_between_heaps() {
    let count = Count::default();
    Heap::new(THREADS, |mut target| {
        for i in 0..ROUNDS {
            Heap::new(THREADS, |mut holder| {
                holder.scope(|h| {
                    target.scope(|t| {
                        for _ in 0..PER_ROUND / 8 {
                            let _ = h.alloc(Hop { tag: count.tag(), far: Some(Far::new(h, t, node(t, &count))) });
                        }
                    });
                });
                // Half the time the holders die by a collection, half with their heap
                if i % 2 == 0 {
                    Heap::collect_group(&mut [&mut holder as &mut dyn GroupMember, &mut target]);
                }
            });
            target.shrink();
            assert_eq!((count.alive(), target.effective()), (0, 0), "round {i}");
        }
    });
}

#[test]
fn heaps() {
    let count = Count::default();
    for _ in 0..ROUNDS {
        Heap::new(THREADS, |mut heap| {
            let kept = heap.scope(|s| (0..PER_ROUND / 8).map(|_| s.global::<NodeB>(node(s, &count))).collect::<Vec<_>>());
            heap.collect_young();
            assert_eq!(count.alive(), kept.len());
        });
        assert_eq!(count.alive(), 0, "a heap takes its objects with it");
    }
}

/// The check itself: one object kept in every round is seen.
#[test]
fn an_object_kept_in_every_round_shows() {
    let count = Count::default();
    Heap::new(THREADS, |mut heap| {
        let mut kept: Vec<ScopeGlobal<'_, '_, NodeB>> = Vec::new();
        for i in 1..=ROUNDS {
            kept.push(heap.scope(|s| s.global(node(s, &count))));
            heap.shrink();
            assert_eq!(count.alive(), i);
            assert_eq!(heap.effective() % i, 0, "as many objects of one size");
            assert!(heap.effective() > 0 && heap.su_current().total > 0);
        }
    });
}
