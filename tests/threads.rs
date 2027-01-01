//! Collector threads are woken for work worth sharing: a small heap is marked and released on the calling thread alone, a large one by several.
#![cfg(not(any(miri, paragc_share_all)))]
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;

use paragc::{Heap, ScopeGlobal, Slot, Trace, Tracer, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(4).unwrap();
const FANOUT: usize = 160;
/// Collections in which another thread may come too late to find work
#[cfg(feature = "std")]
const TRIES: usize = 50;
/// In [`Seen`], the thread that called
const CALLER: u64 = 1;

/// A bit for each thread: collector threads are named paragc-1 and so on.
#[derive(Clone, Default)]
struct Seen(Arc<AtomicU64>);

impl Seen {
    fn note(&self) {
        let me = thread::current().name().and_then(|n| n.strip_prefix("paragc-")?.parse::<u32>().ok()).unwrap_or(0);
        self.0.fetch_or(1 << me, Ordering::Relaxed);
    }

    fn take(&self) -> u64 {
        self.0.swap(0, Ordering::Relaxed)
    }
}

/// Notes the threads that trace it and that drop it.
#[derive(Clone, Default)]
struct Witness {
    traced: Seen,
    dropped: Seen,
}

impl Drop for Witness {
    fn drop(&mut self) {
        self.dropped.note();
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Witness {
    fn trace(&self, _: &mut Tracer<'_>) {
        self.traced.note();
    }
}

#[derive(Trace)]
struct Node<'heap, 'scope> {
    witness: Witness,
    out: Vec<Slot<'heap, 'scope, Node<'heap, 'scope>>>,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

/// Marks a tree of `FANOUT` × `leaves` objects concurrently, then lets go of `gone` leaves of each branch, or of the branches (`None`), and has them released by count. The threads that marked and that released.
fn threads_of(leaves: usize, gone: Option<usize>) -> [u64; 2] {
    let w = Witness::default();
    Heap::numbered(THREADS, 1, |mut heap| {
        let root: ScopeGlobal<'_, '_, NodeB> = heap.scope_shared(|s| {
            let branch = || {
                let out = (0..leaves).map(|_| s.alloc(Node { witness: w.clone(), out: vec![] }).into()).collect();
                s.alloc(Node { witness: w.clone(), out }).into()
            };
            s.global(s.alloc(Node { witness: w.clone(), out: (0..FANOUT).map(|_| branch()).collect() }))
        });
        heap.collect();
        w.traced.take();
        assert!(heap.mark_concurrently());
        let marked = w.traced.take();
        heap.collect();
        assert_eq!(w.dropped.take(), 0, "all of it is held");
        heap.scope_shared(|s| {
            for slot in &s.scope_in(&root).out {
                match gone {
                    Some(n) => slot.get().expect("a branch").out[..n].iter().for_each(|leaf| leaf.set(s, None)),
                    None => slot.set(s, None),
                }
            }
        });
        heap.collect_young();
        [marked, w.dropped.take()]
    })
}

#[test]
fn a_small_heap_stays_on_the_calling_thread() {
    // The last has more objects than a thread takes on alone, in blocks too few to share
    for leaves in [0, 1, 80] {
        assert_eq!(threads_of(leaves, None), [CALLER, CALLER], "{leaves} leaves a branch");
    }
}

#[test]
fn little_to_release_in_a_large_heap_stays_on_the_calling_thread() {
    for _ in 0..10 {
        assert_eq!(threads_of(2000, Some(20))[1], CALLER);
    }
}

#[cfg(feature = "std")]
#[test]
fn a_large_heap_is_shared_out() {
    let mut most = [0, 0];
    for _ in 0..TRIES {
        let seen = threads_of(2000, None);
        most = [0, 1].map(|i| most[i].max(seen[i].count_ones()));
        if most.iter().all(|&n| n > 1) {
            return;
        }
    }
    panic!("the most threads that marked and that released: {most:?}");
}

/// The numbers of the collector threads there are now, in this test's heap: the others have fewer than `from`.
#[cfg(all(feature = "std", target_os = "linux"))]
fn started(from: usize) -> usize {
    let names = std::fs::read_dir("/proc/self/task").unwrap().filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok());
    names.filter_map(|n| n.trim().strip_prefix("paragc-")?.parse::<usize>().ok()).filter(|&n| n >= from).count()
}

#[test]
#[cfg(all(feature = "std", target_os = "linux"))]
fn threads_start_when_there_is_work_for_them() {
    const MOST: usize = 6;
    let w = Witness::default();
    Heap::numbered(NonZeroUsize::new(MOST).unwrap(), 2, |mut heap| {
        for _ in 0..3 {
            heap.scope_shared(|s| _ = s.alloc(Node { witness: w.clone(), out: vec![] }));
            heap.mark_concurrently();
            heap.collect();
        }
        assert_eq!(started(THREADS.get()), 0, "a small heap starts none");
        let root: ScopeGlobal<'_, '_, NodeB> = heap.scope_shared(|s| {
            let out = (0..1_000_000).map(|_| s.alloc(Node { witness: w.clone(), out: vec![] }).into()).collect();
            s.global(s.alloc(Node { witness: w.clone(), out }))
        });
        heap.collect();
        assert_eq!(started(THREADS.get()), MOST - THREADS.get(), "a large one starts them all");
        drop(root);
    });
    assert_eq!(started(THREADS.get()), 0, "they end with their heap");
}
