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

/// Panics when it dies, if armed.
struct Fuse(Arc<AtomicBool>);

impl Drop for Fuse {
    fn drop(&mut self) {
        assert!(!self.0.swap(false, Ordering::AcqRel), "the fuse blew");
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Fuse {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

#[derive(Trace)]
struct Charge<'heap, 'scope> {
    next: Slot<'heap, 'scope, Charge<'heap, 'scope>>,
    fuse: Fuse,
}

brand!(ChargeB = for<'heap, 'scope> Charge<'heap, 'scope>);

/// One destructor among many panics, while the dead are swept or while objects are released by count: the collection reports it, and the heap goes on and ends.
#[test]
fn a_destructor_that_panics_ends_its_collection() {
    const LISTS: usize = if cfg!(miri) { 40 } else { 2_000 };
    const LINKS: usize = if cfg!(miri) { 5 } else { 100 };
    for by_count in [false, true] {
        for parallel in [true, false] {
            ends(move |threads| {
                let armed = Arc::new(AtomicBool::new(false));
                Heap::new(threads, |mut heap| {
                    heap.set_parallel_drop(parallel);
                    let lists: Vec<_> = heap.scope_shared(|s| (0..LISTS).map(|_| s.global::<ChargeB>((1..LINKS).fold(s.alloc(Charge { next: None.into(), fuse: Fuse(Arc::clone(&armed)) }), |head, _| s.alloc(Charge { next: head.into(), fuse: Fuse(Arc::clone(&armed)) })))).collect());
                    if by_count {
                        // Old and counted, and the roots counted as well
                        heap.collect();
                        heap.collect_young();
                    }
                    drop(lists);
                    armed.store(true, Ordering::Release);
                    let blown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        heap.collect_young();
                        heap.collect_young();
                    }));
                    assert!(blown.is_err(), "by count {by_count}, parallel {parallel}: the panic is reported");
                    let kept = heap.scope_shared(|s| list(s, 1000, None));
                    heap.collect();
                    heap.collect_young();
                    heap.scope(|s| assert_eq!(length(s, &kept), 1000));
                });
            });
        }
    }
}

/// Panics when it is traced by a collector thread (or by any, when there is just the caller), if armed. A `Trace` must not, but if it does the other threads that mark do
/// not wait for the one that is gone.
struct Trap {
    armed: Arc<AtomicBool>,
    alone: bool,
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Trap {
    fn trace(&self, _: &mut Tracer<'_>) {
        let here = self.alone || thread::current().name().is_some_and(|n| n.starts_with("paragc-"));
        assert!(!(here && self.armed.swap(false, Ordering::AcqRel)), "the trap shut");
    }
}

#[derive(Trace)]
struct Trapped<'heap, 'scope> {
    next: Slot<'heap, 'scope, Trapped<'heap, 'scope>>,
    trap: Trap,
}

brand!(TrappedB = for<'heap, 'scope> Trapped<'heap, 'scope>);

#[test]
fn a_trace_that_panics_ends_its_collection() {
    const LISTS: usize = if cfg!(miri) { 40 } else { 2_000 };
    // Under Miri as well more than one block, or there is no work for a second thread
    const LINKS: usize = if cfg!(miri) { 50 } else { 100 };
    ends(|threads| {
        let armed = Arc::new(AtomicBool::new(false));
        let blown = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Heap::new(threads, |mut heap| {
                let trap = || Trap { armed: Arc::clone(&armed), alone: threads == NonZeroUsize::MIN };
                let lists: Vec<_> = heap.scope_shared(|s| (0..LISTS).map(|_| s.global::<TrappedB>((1..LINKS).fold(s.alloc(Trapped { next: None.into(), trap: trap() }), |head, _| s.alloc(Trapped { next: head.into(), trap: trap() })))).collect());
                heap.collect();
                armed.store(true, Ordering::Release);
                // The others may come too late for one of them
                for _ in 0..100 {
                    heap.collect();
                }
                drop(lists);
            });
        }));
        assert!(blown.is_err(), "the panic is reported");
        assert!(!armed.load(Ordering::Acquire));
    });
}

/// Counts its death and panics in it, when it is one of those that do.
struct Shell {
    id: usize,
    dead: Arc<AtomicUsize>,
}

/// One in this many panics. Few, as each writes a message and that takes milliseconds on a slow machine, but still some in most blocks.
const DUD: usize = if cfg!(miri) { 7 } else { 997 };

impl Drop for Shell {
    fn drop(&mut self) {
        self.dead.fetch_add(1, Ordering::Relaxed);
        assert!(!self.id.is_multiple_of(DUD), "shell {}", self.id);
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Shell {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(ShellB = for<'heap, 'scope> Shell);

const SHELLS: usize = if cfg!(miri) { 200 } else { 100_000 };

fn shells<'heap>(heap: &Heap<'heap>, dead: &Arc<AtomicUsize>) -> Vec<ScopeGlobal<'heap, 'heap, ShellB>> {
    heap.scope_shared(|s| (0..SHELLS).map(|id| s.global(s.alloc(Shell { id, dead: Arc::clone(dead) }))).collect())
}

/// What a shell said, once: the panic the closure ends with.
fn blown(f: impl FnOnce()) -> String {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).expect_err("a panic is reported");
    *payload.downcast::<String>().expect("a message")
}

/// Many destructors panic in one sweep: one of the panics is reported, once, and everything dead is finalized.
#[test]
fn of_many_destructors_that_panic_one_is_reported_and_all_run() {
    for parallel in [true, false] {
        ends(move |threads| {
            let dead = Arc::new(AtomicUsize::new(0));
            Heap::new(threads, |mut heap| {
                heap.set_parallel_drop(parallel);
                drop(shells(&heap, &dead));
                assert!(blown(|| heap.collect()).starts_with("shell "));
                assert_eq!(dead.load(Ordering::Relaxed), SHELLS, "parallel {parallel}");
                heap.collect();
                assert_eq!(heap.effective(), 0);
            });
        });
    }
}

/// A heap that goes with such objects in it: the panic is reported once they are all finalized. When it goes because of another panic, that one goes on and the process lives.
#[test]
fn a_heap_that_goes_with_panicking_destructors() {
    ends(|threads| {
        for unwinding in [false, true] {
            let dead = Arc::new(AtomicUsize::new(0));
            let said = blown(|| {
                Heap::new(threads, |heap| {
                    let _kept = shells(&heap, &dead);
                    assert!(!unwinding, "{}", "the first");
                });
            });
            assert!(if unwinding { said == "the first" } else { said.starts_with("shell ") }, "{said}");
            assert_eq!(dead.load(Ordering::Relaxed), SHELLS);
        }
    });
}

const REFUSED: &str = "a `Trace` panicked while this heap was marked";

fn panics(f: impl FnOnce()) -> Option<String> {
    let e = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).err()?;
    Some(e.downcast_ref::<String>().cloned().or_else(|| e.downcast_ref::<&str>().map(|s| (*s).to_owned())).unwrap_or_default())
}

struct Watched {
    trap: Trap,
    dead: Arc<AtomicUsize>,
}

impl Drop for Watched {
    fn drop(&mut self) {
        self.dead.fetch_add(1, Ordering::Relaxed);
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Watched {
    fn trace(&self, t: &mut Tracer<'_>) {
        self.trap.trace(t);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        self.trap.trace(t);
    }
}

#[derive(Trace)]
struct Guarded<'heap, 'scope> {
    next: Slot<'heap, 'scope, Guarded<'heap, 'scope>>,
    watched: Watched,
}

brand!(GuardedB = for<'heap, 'scope> Guarded<'heap, 'scope>);

const LINKED: usize = 50;

fn guarded<'heap>(s: &Scope<'heap, '_>, lists: usize, watched: &impl Fn() -> Watched) -> Vec<ScopeGlobal<'heap, 'heap, GuardedB>> {
    let list = |_| s.global((1..LINKED).fold(s.alloc(Guarded { next: None.into(), watched: watched() }), |head, _| s.alloc(Guarded { next: head.into(), watched: watched() })));
    (0..lists).map(list).collect()
}

/// Marking that a `Trace` broke off leaves objects marked whose edges nobody followed, so what comes after would free live ones: whoever catches the panic is refused everything but dropping
/// the heap, which finalizes each object once.
#[test]
fn a_heap_whose_marking_broke_off_is_refused() {
    const LISTS: usize = if cfg!(miri) { 20 } else { 1_000 };
    type Way = (&'static str, fn(&mut Heap<'_>));
    let ways: [Way; 5] = [
        ("full", |h| h.collect()),
        ("young", |h| h.collect_young()),
        ("concurrent", |h| {
            h.mark_concurrently();
        }),
        ("in a scope", |h| {
            h.scope(|s| {
                let _ = node(s, 0);
                s.collect();
            });
        }),
        ("shrinking", |h| h.shrink()),
    ];
    for (way, collect) in ways {
        // With holes in the blocks a full collection moves objects
        for holes in [false, true] {
            ends(move |_| {
                let (armed, dead) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
                let mut made = 0;
                Heap::new(THREADS[1], |mut heap| {
                    let watched = || Watched { trap: Trap { armed: Arc::clone(&armed), alone: true }, dead: Arc::clone(&dead) };
                    let mut lists = heap.scope_shared(|s| guarded(s, LISTS, &watched));
                    made += LISTS * LINKED;
                    if holes {
                        let mut at = 0;
                        lists.retain(|_| {
                            at += 1;
                            at % 8 == 0
                        });
                        heap.collect();
                        // For a young collection to find
                        lists.extend(heap.scope_shared(|s| guarded(s, 1, &watched)));
                        made += LINKED;
                    }
                    armed.store(true, Ordering::Release);
                    assert!(panics(|| collect(&mut heap)).is_some(), "{way}: the panic is reported");
                    assert!(!armed.load(Ordering::Acquire));
                    let refused = |what: &str, f: &mut dyn FnMut()| {
                        let why = panics(f).unwrap_or_else(|| panic!("{way}: {what} went on"));
                        assert!(why.starts_with(REFUSED), "{way}: {what}: {why}");
                    };
                    for _ in 0..2 {
                        refused("a scope", &mut || heap.scope(|_| ()));
                        refused("a shared scope", &mut || heap.scope_shared(|_| ()));
                        refused("a collection", &mut || heap.collect());
                        refused("a young one", &mut || heap.collect_young());
                        refused("a concurrent one", &mut || {
                            heap.mark_concurrently();
                        });
                        refused("a snapshot", &mut || {
                            heap.snapshot();
                        });
                        refused("a group", &mut || Heap::collect_group(&mut [&mut heap as &mut dyn GroupMember]));
                    }
                    drop(lists);
                });
                assert_eq!(dead.load(Ordering::Relaxed), made, "{way}, holes {holes}: each object dies once");
            });
        }
    }
}

/// A destructor that panics leaves the heap whole: a scope that collected, and caught that, goes on allocating beside what it holds.
#[test]
fn a_scope_goes_on_after_a_destructor_panicked() {
    const LINKS: usize = if cfg!(miri) { 300 } else { 20_000 };
    ends(|threads| {
        let armed = Arc::new(AtomicBool::new(false));
        Heap::new(threads, |mut heap| {
            heap.scope(|s| {
                let mut kept = vec![list(s, LINKS, None)];
                for round in 0..5 {
                    for _ in 0..10 {
                        s.alloc(Charge { next: None.into(), fuse: Fuse(Arc::clone(&armed)) });
                    }
                    armed.store(true, Ordering::Release);
                    let blown = panics(|| if round % 2 == 0 { s.collect() } else { s.collect_young() });
                    assert_eq!(blown.as_deref(), Some("the fuse blew"));
                    kept.push(list(s, LINKS, None));
                    s.collect_young();
                    kept.push(list(s, LINKS, None));
                    for head in &kept {
                        let mut at = Some(s.scope_in(head));
                        for value in (0..LINKS).rev() {
                            let n = at.expect("the list is whole");
                            assert_eq!(n.value, value);
                            at = n.next.get();
                        }
                        assert!(at.is_none());
                    }
                }
            });
        });
    });
}

/// Collects a heap in its destructor.
struct Late<'a, 'heap>(&'a mut Heap<'heap>);

impl Drop for Late<'_, '_> {
    fn drop(&mut self) {
        assert!(thread::panicking());
        self.0.collect();
        self.0.collect_young();
    }
}

/// A collection that runs while its caller unwinds from something else marks like any other, and its threads end.
#[test]
fn a_collection_while_unwinding_ends() {
    ends(|threads| {
        Heap::new(threads, |mut heap| {
            let kept: Vec<_> = heap.scope_shared(|s| (0..if cfg!(miri) { 4 } else { 200 }).map(|_| list(s, 500, None)).collect());
            for _ in 0..if cfg!(miri) { 2 } else { 50 } {
                let blown = panics(|| {
                    let _late = Late(&mut heap);
                    panic!("something else");
                });
                assert_eq!(blown.as_deref(), Some("something else"));
            }
            heap.scope(|s| assert!(kept.iter().all(|head| length(s, head) == 500)));
        });
    });
}

/// Threads that open scopes all the time wait at one door while concurrent marking begins again and again.
#[test]
fn many_threads_at_one_door() {
    ends(|threads| {
        Heap::new(threads, |heap| {
            let kept = heap.scope_shared(|s| list(s, 1000, None));
            let done = AtomicBool::new(false);
            let mut heap = heap;
            for _ in 0..if cfg!(miri) { 2 } else { 100 } {
                done.store(false, Ordering::Release);
                thread::scope(|t| {
                    for _ in 0..2 * MUTATORS {
                        t.spawn(|| {
                            while !done.load(Ordering::Acquire) {
                                heap.scope_shared(|s| {
                                    let _ = node(s, 1);
                                });
                            }
                        });
                    }
                    heap.mark_concurrently();
                    done.store(true, Ordering::Release);
                });
                heap.collect();
            }
            heap.scope(|s| assert_eq!(length(s, &kept), 1000));
        });
    });
}
