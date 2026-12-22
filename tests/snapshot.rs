//! Snapshots list what is alive: every object once, with its type and size, what it holds, and why it stays.
use std::collections::HashSet;
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::thread;

use paragc::{Far, Handle, Heap, Scope, ScopeGlobal, ScopeLocal, Slot, Snapshot, Trace, Weak, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();

#[derive(Trace)]
struct Node<'heap, 'scope> {
    left: Slot<'heap, 'scope, Node<'heap, 'scope>>,
    right: Slot<'heap, 'scope, Node<'heap, 'scope>>,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

#[derive(Trace)]
struct Leaf(u64);

brand!(LeafB = for<'heap, 'scope> Leaf);

#[derive(Trace)]
struct Mixed<'heap, 'scope> {
    leaves: Vec<ScopeLocal<'heap, 'scope, Leaf>>,
    handle: Option<Handle<'heap, 'scope, Leaf>>,
    weak: Vec<Weak<'heap, LeafB>>,
}

brand!(MixedB = for<'heap, 'scope> Mixed<'heap, 'scope>);

type Root<'heap, B> = ScopeGlobal<'heap, 'heap, B>;

fn node<'heap, 's>(s: &'s Scope<'heap, '_>) -> ScopeLocal<'heap, 's, Node<'heap, 's>> {
    s.alloc(Node { left: None.into(), right: None.into() })
}

fn count(snapshot: &Snapshot, name: &str) -> usize {
    snapshot.objects().iter().filter(|o| o.type_name.ends_with(name) || o.type_name.contains(&format!("{name}<"))).count()
}

/// What holds of every snapshot of a heap with nothing charged outside it.
fn check(heap: &mut Heap<'_>) -> Snapshot {
    let snapshot = heap.snapshot();
    let objects = snapshot.objects();
    assert_eq!(objects.iter().map(|o| o.bytes).sum::<usize>(), heap.effective(), "the sizes add up to what the heap counts");
    assert_eq!(objects.iter().map(|o| o.address).collect::<HashSet<_>>().len(), objects.len(), "every object is listed once");
    for object in 0..objects.len() {
        let path = snapshot.path_to(object);
        assert!(snapshot.roots().contains(&path[0]) && path.last() == Some(&object));
        assert!(path.windows(2).all(|step| snapshot.holds(step[0]).contains(&step[1])), "each holds the next");
    }
    snapshot
}

#[test]
fn an_empty_heap_and_one_with_garbage_only() {
    Heap::new(THREADS, |mut heap| {
        assert!(check(&mut heap).objects().is_empty());
        heap.scope(|s| (0..1000).for_each(|_| _ = node(s)));
        let snapshot = check(&mut heap);
        assert!(snapshot.objects().is_empty() && snapshot.roots().is_empty(), "{snapshot:?}");
    });
}

#[test]
fn shared_objects_and_rings_are_listed_once_with_every_edge() {
    Heap::new(THREADS, |mut heap| {
        let _root: Root<'_, NodeB> = heap.scope(|s| {
            let (top, a, b, end) = (node(s), node(s), node(s), node(s));
            top.left.set(s, Some(a));
            top.right.set(s, Some(b));
            a.left.set(s, Some(end));
            b.left.set(s, Some(end));
            b.right.set(s, Some(end));
            end.right.set(s, Some(top));
            s.global(top)
        });
        let snapshot = check(&mut heap);
        assert_eq!((count(&snapshot, "Node"), snapshot.objects().len()), (4, 4));
        assert_eq!(snapshot.roots(), [0]);
        assert_eq!([0, 1, 2, 3].map(|o| snapshot.holds(o).to_vec()), [vec![1, 2], vec![3], vec![3, 3], vec![0]]);
        assert_eq!(snapshot.path_to(3), [0, 1, 3]);
    });
}

#[test]
fn every_kind_of_reference_shows_but_weak_ones() {
    Heap::new(THREADS, |mut heap| {
        let _root: Root<'_, MixedB> = heap.scope(|s| {
            let weak = vec![s.weak::<LeafB>(s.alloc(Leaf(0)))];
            s.global(s.alloc(Mixed { leaves: (1..=3).map(|i| s.alloc(Leaf(i))).collect(), handle: Some(s.alloc_handle(Leaf(4))), weak }))
        });
        let snapshot = check(&mut heap);
        assert_eq!((count(&snapshot, "Mixed"), count(&snapshot, "Leaf")), (1, 4), "the leaf only a weak reference points at is gone");
        assert_eq!(snapshot.holds(0).len(), 4);
    });
}

#[test]
fn sizes_of_large_objects() {
    Heap::new(THREADS, |mut heap| {
        let _roots: Vec<Root<'_, LeafB>> = heap.scope(|s| [0, 40_000, 5 << 20].map(|size| s.global(s.alloc_tail(Leaf(0), size, |t| t.fill(MaybeUninit::new(0))))).into());
        let snapshot = check(&mut heap);
        assert!(snapshot.objects().iter().zip([0, 40_000, 5 << 20]).all(|(o, size)| o.bytes >= size && o.bytes < size + 1024), "{snapshot:?}");
    });
}

#[test]
fn an_object_goes_with_the_root_that_held_it() {
    Heap::new(THREADS, |mut heap| {
        let mut roots: Vec<Root<'_, NodeB>> = heap.scope(|s| {
            let shared = node(s);
            let hold = |s| {
                let n = node(s);
                n.left.set(s, Some(shared));
                s.global(n)
            };
            vec![hold(s), hold(s)]
        });
        assert_eq!(check(&mut heap).objects().len(), 3);
        roots.pop();
        let snapshot = check(&mut heap);
        assert_eq!((snapshot.objects().len(), snapshot.path_to(1)), (2, vec![0, 1]));
        roots.pop();
        assert!(check(&mut heap).objects().is_empty());
    });
}

/// Taken again and again between allocations, young collections and concurrent marking, from in a scope too; the heap goes on as if it had not been.
#[test]
fn taken_while_the_heap_is_at_work() {
    const ROUNDS: usize = if cfg!(miri) { 2 } else { 20 };
    Heap::new(THREADS, |mut heap| {
        let mut kept: Vec<Root<'_, NodeB>> = Vec::new();
        for round in 1..=ROUNDS {
            let shared = &heap;
            thread::scope(|t| {
                let makers: Vec<_> = (0..4)
                    .map(|_| {
                        t.spawn(|| {
                            shared.scope_shared(|s| {
                                (0..500).for_each(|_| _ = node(s));
                                s.global(node(s))
                            })
                        })
                    })
                    .collect();
                shared.mark_concurrently();
                kept.extend(makers.into_iter().map(|m| m.join().expect("a maker")));
            });
            assert_eq!(check(&mut heap).objects().len(), 4 * round);
            heap.collect_young();
            heap.scope(|s| {
                let next = s.scope(|s| s.scope_out::<NodeB>(node(s)));
                assert_eq!(s.snapshot().objects().len(), 4 * round + 1);
                drop(next);
            });
        }
        kept.clear();
        heap.collect();
        assert_eq!(heap.effective(), 0, "a snapshot keeps nothing alive");
    });
}

#[derive(Trace)]
struct Hop<'heap, 'scope> {
    far: Far<'heap, 'scope, LeafB>,
}

brand!(HopB = for<'heap, 'scope> Hop<'heap, 'scope>);

#[test]
fn what_another_heap_holds_is_a_root() {
    Heap::new(THREADS, |mut target| {
        Heap::new(THREADS, |mut holder| {
            let hop: Root<'_, HopB> = holder.scope(|h| target.scope(|t| h.global(h.alloc(Hop { far: Far::new(h, t, t.alloc(Leaf(1))) }))));
            assert_eq!(target.scope(|t| holder.scope(|h| h.scope_in(&hop).far.get(t).0)), 1);
            assert_eq!(check(&mut target).roots(), [0]);
            let own = check(&mut holder);
            assert_eq!((own.objects().len(), own.holds(0).len()), (1, 0), "the other heap's object is not listed here");
        });
        assert!(check(&mut target).objects().is_empty());
    });
}
