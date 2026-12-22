//! Nothing waits forever: every mix of allocating, collecting, asking and leaving ends within a time limit, and what is alive is still there.
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use paragc::{Far, GroupMember, Heap, Scope, ScopeGlobal, ScopeLocal, Slot, SuEdge, SuMeasure, SuTrigger, Tlab, Trace, Tracer, brand};

const LIMIT: Duration = Duration::from_secs(if cfg!(miri) { 600 } else { 60 });
const THREADS: [NonZeroUsize; 2] = [NonZeroUsize::MIN, NonZeroUsize::new(4).unwrap()];
const MUTATORS: usize = 4;
const ROUNDS: usize = if cfg!(miri) { 2 } else { 30 };
const PER_ROUND: usize = if cfg!(miri) { 50 } else { 5_000 };

struct Tag(Option<Arc<AtomicUsize>>);

impl Drop for Tag {
    fn drop(&mut self) {
        if let Some(count) = &self.0 {
            count.fetch_add(1, Ordering::Relaxed);
        }
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Tag {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

#[derive(Trace)]
struct Node<'heap, 'scope> {
    value: usize,
    next: Slot<'heap, 'scope, Node<'heap, 'scope>>,
    tag: Tag,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

fn node<'heap, 's>(s: &'s Scope<'heap, '_>, value: usize) -> ScopeLocal<'heap, 's, Node<'heap, 's>> {
    s.alloc(Node { value, next: None.into(), tag: Tag(None) })
}

/// A list of `len` nodes with garbage between them.
fn list<'heap>(s: &Scope<'heap, '_>, len: usize, tag: Option<&Arc<AtomicUsize>>) -> ScopeGlobal<'heap, 'heap, NodeB> {
    let mut head = None;
    for value in 0..len {
        head = Some(s.alloc(Node { value, next: head.into(), tag: Tag(tag.cloned()) }));
        let _ = node(s, value);
    }
    s.global(head.expect("at least one node"))
}

fn length<'heap>(s: &Scope<'heap, '_>, head: &ScopeGlobal<'heap, 'heap, NodeB>) -> usize {
    let mut len = 0;
    let mut at = Some(s.scope_in(head));
    while let Some(n) = at {
        len += 1;
        at = n.next.get();
    }
    len
}

/// Runs `body` on a thread of its own; None when it has not ended after `limit`. A panic in it goes on here.
fn within(limit: Duration, body: impl FnOnce() + Send + 'static) -> Option<()> {
    let (done, wait) = mpsc::channel();
    let runs = thread::spawn(move || {
        body();
        let _ = done.send(());
    });
    match wait.recv_timeout(limit) {
        Err(RecvTimeoutError::Timeout) => None,
        Ok(()) | Err(RecvTimeoutError::Disconnected) => runs.join().map_or_else(|e| std::panic::resume_unwind(e), Some),
    }
}

/// With one collector thread and with several.
fn ends(body: impl Fn(NonZeroUsize) + Clone + Send + 'static) {
    for threads in THREADS {
        let body = body.clone();
        assert!(within(LIMIT, move || body(threads)).is_some(), "still running after {LIMIT:?} with {threads} collector threads");
    }
}

/// The check itself.
#[test]
fn what_never_ends_is_noticed() {
    let (keep, never) = mpsc::channel::<()>();
    assert!(within(Duration::from_millis(100), move || _ = never.recv()).is_none());
    drop(keep);
    assert!(within(LIMIT, || ()).is_some());
}

#[test]
fn threads_allocate_while_others_mark_and_sweep() {
    ends(|threads| {
        Heap::new(threads, |mut heap| {
            for _ in 0..ROUNDS {
                let running = AtomicUsize::new(MUTATORS);
                let shared = &heap;
                let kept: Vec<_> = thread::scope(|t| {
                    let mutators: Vec<_> = (0..MUTATORS)
                        .map(|_| {
                            t.spawn(|| {
                                let kept = shared.scope_shared(|s| list(s, PER_ROUND, None));
                                running.fetch_sub(1, Ordering::Release);
                                kept
                            })
                        })
                        .collect();
                    t.spawn(|| {
                        while running.load(Ordering::Acquire) > 0 {
                            shared.mark_concurrently();
                            shared.sweep_concurrently();
                            let _ = (shared.su_current(), shared.stats());
                        }
                    });
                    mutators.into_iter().map(|m| m.join().expect("a mutator")).collect()
                });
                heap.collect();
                heap.scope(|s| assert!(kept.iter().all(|k| length(s, k) == PER_ROUND)));
            }
        });
    });
}

#[test]
fn marking_waits_for_a_scope_that_ends_later() {
    ends(|threads| {
        Heap::new(threads, |heap| {
            let (enter, entered) = mpsc::channel();
            thread::scope(|t| {
                t.spawn(|| {
                    heap.scope_shared(|s| {
                        enter.send(()).expect("it is waited for");
                        thread::sleep(Duration::from_millis(50));
                        let _ = list(s, PER_ROUND, None);
                    });
                });
                entered.recv().expect("the scope is open");
                assert!(heap.mark_concurrently());
            });
        });
    });
}

#[test]
fn collections_asked_for_from_everywhere_are_answered_once_a_round() {
    ends(|threads| {
        Heap::new(threads, |mut heap| {
            let asked = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&asked);
            heap.on_collect_needed(move || _ = seen.fetch_add(1, Ordering::Relaxed));
            for round in 1..=ROUNDS {
                let shared = &heap;
                let answered = AtomicUsize::new(0);
                thread::scope(|t| {
                    t.spawn(|| shared.scope_shared(|s| _ = list(s, PER_ROUND, None)));
                    for _ in 0..MUTATORS {
                        t.spawn(|| (0..100).for_each(|_| _ = answered.fetch_add(shared.request_collect().into(), Ordering::Relaxed)));
                    }
                });
                assert_eq!((answered.into_inner(), asked.load(Ordering::Relaxed)), (1, round), "one asker is told that it was the first");
                heap.collect();
            }
        });
    });
}

/// The threshold is below what a collection's own bookkeeping and one object take, so every safe point collects; it goes on all the same.
#[test]
fn a_threshold_smaller_than_a_block_does_not_collect_in_a_circle() {
    ends(|threads| {
        Heap::new(threads, |mut heap| {
            heap.set_collect_threshold(NonZeroUsize::new(1));
            let kept = heap.scope(|s| list(s, 100, None));
            for _ in 0..ROUNDS {
                heap.scope(|s| _ = node(s, 0));
                assert!(heap.collect_if_needed());
                assert!(!heap.collect_if_needed(), "nothing was taken since");
            }
            heap.scope(|s| assert_eq!(length(s, &kept), 100));
        });
    });
}

/// A hook runs inside an allocation. Another thread may allocate, ask and be told meanwhile, and the hook may wait for it.
#[test]
fn a_hook_waits_for_another_thread_of_the_same_heap() {
    ends(|threads| {
        let ((hook, hooked), ended) = (mpsc::channel(), Arc::new(AtomicBool::new(false)));
        Heap::new(threads, |mut heap| {
            let (first, over) = (AtomicBool::new(true), Arc::clone(&ended));
            heap.watch_su(0, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &[NonZeroUsize::MIN], move |_| {
                if first.swap(false, Ordering::AcqRel) {
                    hook.send(thread::current()).expect("the other thread waits for it");
                    while !over.load(Ordering::Acquire) {
                        thread::park();
                    }
                }
            });
            let (shared, ended) = (&heap, &ended);
            thread::scope(|t| {
                t.spawn(|| shared.scope_shared(|s| _ = list(s, PER_ROUND, None)));
                t.spawn(move || {
                    let waiting = hooked.recv().expect("a hook is called");
                    shared.scope_shared(|s| _ = list(s, PER_ROUND, None));
                    shared.request_collect();
                    shared.sweep_concurrently();
                    ended.store(true, Ordering::Release);
                    waiting.unpark();
                });
            });
        });
    });
}

#[test]
fn threads_leave_with_buffers_open_and_heaps_go_while_unswept() {
    ends(|threads| {
        let dead = Arc::new(AtomicUsize::new(0));
        for round in 1..=ROUNDS {
            Heap::new(threads, |mut heap| {
                let shared = &heap;
                thread::scope(|t| {
                    for _ in 0..MUTATORS {
                        t.spawn(|| {
                            let mut tlab = Tlab::default();
                            shared.scope_shared_in(&mut tlab, |s| _ = list(s, PER_ROUND, Some(&dead)));
                        });
                    }
                });
                heap.finish_marking();
            });
            assert_eq!(dead.load(Ordering::Relaxed), round * MUTATORS * PER_ROUND);
        }
    });
}

/// Freed one after the other rather than each inside the last one's destructor.
#[test]
fn a_million_links_are_marked_and_freed() {
    const LINKS: usize = if cfg!(miri) { 1_000 } else { 1_000_000 };
    ends(|threads| {
        let dead = Arc::new(AtomicUsize::new(0));
        Heap::new(threads, |mut heap| {
            let kept = heap.scope(|s| list(s, LINKS, Some(&dead)));
            heap.collect();
            heap.collect_young();
            assert_eq!(dead.load(Ordering::Relaxed), 0);
            heap.scope(|s| assert_eq!(length(s, &kept), LINKS));
            drop(kept);
            heap.collect();
            assert_eq!(dead.load(Ordering::Relaxed), LINKS);
        });
    });
}

#[derive(Trace)]
struct Hop<'heap, 'scope> {
    far: Far<'heap, 'scope, NodeB>,
}

/// Two heaps that point at each other are collected as a group while each is collected alone in between.
#[test]
fn heaps_that_hold_each_other_are_collected_in_turn() {
    fn point(from: &mut Heap<'_>, to: &mut Heap<'_>) {
        from.scope(|f| to.scope(|t| _ = f.alloc(Hop { far: Far::new(f, t, node(t, 1)) }).far.get(t).value));
    }
    ends(|threads| {
        Heap::new(threads, |mut a| {
            Heap::new(threads, |mut b| {
                for _ in 0..ROUNDS {
                    for _ in 0..50 {
                        point(&mut a, &mut b);
                        point(&mut b, &mut a);
                    }
                    a.collect();
                    b.collect_young();
                    Heap::collect_group(&mut [&mut a as &mut dyn GroupMember, &mut b]);
                }
                assert_eq!((a.effective(), b.effective()), (0, 0));
            });
        });
    });
}

/// A hook cannot reach its heap: the heap is borrowed while it is set. A runtime that gets around this and allocates in a hook, or asks for a collection there, is
/// not told again from inside, ends, and loses nothing.
#[test]
fn a_hook_that_uses_its_heap_all_the_same() {
    const LINKS: usize = if cfg!(miri) { 2_000 } else { 200_000 };
    ends(|threads| {
        let (home, told) = (Arc::new(AtomicPtr::<Heap<'static>>::default()), Arc::new(AtomicUsize::new(0)));
        // SAFETY: only this heap's references are used with it
        let mut heap = unsafe { Heap::new_unchecked(threads) };
        let depth = AtomicUsize::new(0);
        let (reach, seen) = (Arc::clone(&home), Arc::clone(&told));
        let within = move || {
            // SAFETY: null, or the heap below, which stays where it is and is only shared until this is null again
            let Some(heap) = (unsafe { reach.load(Ordering::Acquire).as_ref() }) else { return };
            seen.fetch_add(1, Ordering::Relaxed);
            assert!(depth.fetch_add(1, Ordering::AcqRel) < 64, "hooks inside hooks");
            let kept = heap.scope_shared(|s| list(s, 100, None));
            heap.scope_shared(|s| assert_eq!(length(s, &kept), 100));
            heap.request_collect();
            depth.fetch_sub(1, Ordering::AcqRel);
        };
        let within = Arc::new(within);
        let again = Arc::clone(&within);
        heap.on_collect_needed(move || within());
        heap.watch_su(0, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &[1, 8, 64].map(|su| NonZeroUsize::new(su).unwrap()), move |_| again());
        heap.set_collect_threshold(NonZeroUsize::new(1 << 20));
        home.store((&raw const heap).cast_mut(), Ordering::Release);
        let kept = heap.scope_shared(|s| list(s, LINKS, None));
        home.store(std::ptr::null_mut(), Ordering::Release);
        heap.collect();
        heap.scope(|s| assert_eq!(length(s, &kept), LINKS));
        assert!(told.load(Ordering::Relaxed) >= if cfg!(miri) { 1 } else { 3 });
    });
}
