//! The write barrier puts a slot on the remembered set once between two collections, however often it is written: what the slot holds at the next collection is alive, whatever was
//! written before and whichever collections came between.
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;

use paragc::{GroupMember, Heap, ScopeGlobal, ScopeLocal, Slot, Trace, Tracer, WordSlot, YoungEvacuation, brand};

const MODES: [YoungEvacuation; 3] = [YoungEvacuation::Off, YoungEvacuation::SkipRemembered, YoungEvacuation::Full];
const THREADS: [NonZeroUsize; 2] = [NonZeroUsize::MIN, NonZeroUsize::new(4).unwrap()];
const STEPS: u32 = if cfg!(miri) { 2 } else { 5 };
const ROUNDS: usize = if cfg!(miri) { 2 } else { 100 };
const WRITES: usize = if cfg!(miri) { 10 } else { 500 };
/// Bits at the top of a pointer word (any above paragc's `WORD_POINTER_MIN` will do)
const TAG: u64 = 0xFFF9 << 48;

/// Sets its flag when the object dies.
struct Tag(Arc<AtomicBool>);

impl Drop for Tag {
    fn drop(&mut self) {
        assert!(!self.0.swap(true, Ordering::Relaxed), "finalized twice");
    }
}

// SAFETY: no pointers into the heap
unsafe impl Trace for Tag {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

/// Both kinds of slot, written alike.
#[derive(Trace)]
struct Node<'heap, 'scope> {
    slot: Slot<'heap, 'scope, Node<'heap, 'scope>>,
    word: WordSlot<'heap, 'scope>,
    tag: Tag,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

type Flag = Arc<AtomicBool>;

fn node<'heap, 'scope>() -> (Node<'heap, 'scope>, Flag) {
    let flag = Flag::default();
    (Node { slot: Slot::default(), word: WordSlot::new(0), tag: Tag(Arc::clone(&flag)) }, flag)
}

#[derive(Clone, Copy, Debug)]
enum Step {
    /// An object that was there from the start
    WriteOld,
    /// Two new objects, one in each slot
    WriteNew,
    Clear,
    Young,
    Full,
    Group,
    /// Marks concurrently; the round goes on until the next collection
    Mark,
}

const ALL: [Step; 7] = [Step::WriteOld, Step::WriteNew, Step::Clear, Step::Young, Step::Full, Step::Group, Step::Mark];

/// One heap whose holder takes the steps.
struct Keeper<'h, 'heap> {
    heap: &'h mut Heap<'heap>,
    holder: ScopeGlobal<'heap, 'heap, NodeB>,
    old: ScopeGlobal<'heap, 'heap, NodeB>,
    /// Whether what the slots hold now has died
    held: Vec<Flag>,
    made: Vec<Flag>,
}

impl<'h, 'heap> Keeper<'h, 'heap> {
    fn new(heap: &'h mut Heap<'heap>) -> Self {
        let (holder, old, made) = heap.scope_shared(|s| {
            let ((holder, a), (old, b)) = (node(), node());
            (s.global::<NodeB>(s.alloc(holder)), s.global::<NodeB>(s.alloc(old)), vec![a, b])
        });
        Self { heap, holder, old, held: Vec::new(), made }
    }

    fn write(&mut self, new: bool) {
        let (holder, old) = (&self.holder, &self.old);
        let made = self.heap.scope_shared(|s| {
            let (at, mut made) = (s.scope_in(holder), Vec::new());
            let mut value = || {
                if !new {
                    return s.scope_in(old);
                }
                let (n, flag) = node();
                made.push(flag);
                s.alloc(n)
            };
            let (a, b): (ScopeLocal<'_, '_, Node<'_, '_>>, _) = (value(), value());
            at.slot.set(s, Some(a));
            at.word.set(s, TAG | b.as_ptr().expose_provenance() as u64);
            made
        });
        self.held.clone_from(&made);
        self.made.extend(made);
    }

    fn step(&mut self, step: Step) {
        match step {
            Step::WriteOld => self.write(false),
            Step::WriteNew => self.write(true),
            Step::Clear => {
                let holder = &self.holder;
                self.heap.scope_shared(|s| {
                    let at = s.scope_in(holder);
                    at.slot.set(s, None);
                    at.word.set(s, 0);
                });
                self.held.clear();
            }
            Step::Young => self.heap.collect_young(),
            Step::Full => self.heap.collect(),
            Step::Group => Heap::collect_group(&mut [&mut *self.heap as &mut dyn GroupMember]),
            Step::Mark => {
                self.heap.mark_concurrently();
            }
        }
    }

    fn dead(flags: &[Flag]) -> usize {
        flags.iter().filter(|f| f.load(Ordering::Relaxed)).count()
    }

    /// Everything dies once nothing holds it.
    fn end(self) {
        drop((self.holder, self.old));
        self.heap.collect();
        self.heap.collect();
        assert_eq!(Self::dead(&self.made), self.made.len(), "an object nothing holds stayed");
    }
}

/// Every sequence of steps, on a holder that is new, that a young collection promoted before counting began, and that is counted.
#[test]
fn what_an_old_slot_holds_lives_after_any_steps() {
    let kinds = ALL.len();
    thread::scope(|t| {
        for mode in MODES {
            for age in [None, Some(Step::Young), Some(Step::Full)] {
                t.spawn(move || {
                    for case in 0..kinds.pow(STEPS) {
                        let steps: Vec<Step> = (0..STEPS).map(|i| ALL[case / kinds.pow(i) % kinds]).collect();
                        Heap::new(NonZeroUsize::MIN, |mut heap| {
                            heap.set_young_evacuation(mode);
                            let mut h = Keeper::new(&mut heap);
                            for step in age.iter().chain(&steps).chain(&[Step::Young]) {
                                h.step(*step);
                                assert_eq!(Keeper::dead(&h.held), 0, "{mode:?}, {age:?} then {steps:?}: at {step:?} what the holder holds died");
                            }
                            h.end();
                        });
                    }
                });
            }
        }
    });
}

/// Threads write new objects into one slot at once: the last one in is alive after each collection, the others die.
#[test]
fn threads_that_write_one_slot_at_once_lose_nothing() {
    for threads in THREADS {
        for mode in MODES {
            Heap::new(threads, |mut heap| {
                heap.set_young_evacuation(mode);
                let made = AtomicUsize::new(0);
                let mut h = Keeper::new(&mut heap);
                h.step(Step::Full);
                for round in 0..ROUNDS {
                    let (heap, holder) = (&*h.heap, &h.holder);
                    thread::scope(|t| {
                        for _ in 0..4 {
                            t.spawn(|| {
                                heap.scope_shared(|s| {
                                    for _ in 0..WRITES {
                                        s.scope_in(holder).slot.set(s, Some(s.alloc(node().0)));
                                        made.fetch_add(1, Ordering::Relaxed);
                                    }
                                });
                            });
                        }
                    });
                    if round % 10 == 9 {
                        h.step(Step::Mark);
                    }
                    h.step(Step::Young);
                    h.heap.scope_shared(|s| {
                        let held = s.scope_in(&h.holder).slot.get().expect("just written");
                        assert!(!held.tag.0.load(Ordering::Relaxed), "{threads} threads, {mode:?}, round {round}: what the slot holds died");
                    });
                }
                assert_eq!(made.into_inner(), ROUNDS * WRITES * 4);
                h.end();
            });
        }
    }
}
