//! Storage units: the two measures, and hooks on rising, falling and fast growing usage.
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::sync::Arc;
#[cfg(feature = "std")]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
#[cfg(feature = "std")]
use std::time::Duration;

use paragc::{BYTES_PER_SU, Heap, Scope, ScopeGlobal, SuEdge, SuEvent, SuMeasure, SuTrigger, SuUsage, Trace, Tracer, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const SU: usize = BYTES_PER_SU;
/// An object of [`Words`] with its header
const OBJECT: usize = 128;
#[cfg(feature = "std")]
const LONG: Duration = Duration::from_secs(600);

struct Words(#[expect(dead_code, reason = "the words only take room")] [u8; 64]);

// SAFETY: no pointers
unsafe impl Trace for Words {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

brand!(WordsB = for<'heap, 'scope> Words);

type Kept<'heap> = Vec<ScopeGlobal<'heap, 'heap, WordsB>>;

fn fill<'heap>(s: &Scope<'heap, '_>, objects: usize, mut keep: impl FnMut(usize) -> bool) -> Kept<'heap> {
    let mut kept = Vec::new();
    for i in 0..objects {
        let gc = s.alloc_tail(Words([0; 64]), OBJECT, |t| t.fill(MaybeUninit::new(0)));
        if keep(i) {
            kept.push(s.global(gc));
        }
    }
    kept
}

fn level(su: usize) -> NonZeroUsize {
    NonZeroUsize::new(su).unwrap()
}

/// What a hook was told, all of it so far.
struct Told {
    told: Receiver<SuEvent>,
    events: Vec<SuEvent>,
}

impl Told {
    fn events(&mut self) -> &[SuEvent] {
        self.events.extend(self.told.try_iter());
        &self.events
    }
}

/// Sets a hook that records every event it is told.
fn watched(heap: &mut Heap<'_>, watch: u32, measure: SuMeasure, edge: SuEdge, su: usize) -> Told {
    let (tell, told) = channel();
    heap.watch_su(watch, SuTrigger { measure, edge }, &[level(su)], move |e| tell.send(*e).unwrap());
    Told { told, events: Vec::new() }
}

fn totals(told: &mut Told) -> Vec<usize> {
    told.events().iter().map(|e| e.usage.total).collect()
}

#[test]
fn units_round_up() {
    Heap::numbered(THREADS, 1, |heap| {
        assert_eq!(heap.su_current(), SuUsage::default(), "an empty heap takes nothing");
        let mut charge = heap.charge_external(1);
        assert_eq!(heap.su_current(), SuUsage { total: 1, effective: 1 }, "a unit begun counts");
        charge.merge(heap.charge_external(SU - 1));
        assert_eq!(heap.su_current().total, 1, "a full unit is still one");
        charge.merge(heap.charge_external(1));
        assert_eq!((heap.su_current().total, heap.stats().su.total), (2, 2));
        drop(charge);
        assert_eq!(heap.su_current(), SuUsage::default());
    });
}

#[test]
fn fragmentation_is_in_the_total_and_not_in_the_effective_measure() {
    Heap::numbered(THREADS, 2, |mut heap| {
        heap.set_young_evacuation(paragc::YoungEvacuation::Off);
        let mut each = 0;
        let kept = heap.scope(|s| {
            let one = fill(s, 1, |_| true);
            each = s.effective();
            drop(one);
            let kept = fill(s, 40_000, |i| i % 8 == 0);
            assert_eq!(s.effective(), 40_001 * each, "every object counts, to the byte");
            kept
        });
        assert_eq!(heap.effective(), 40_001 * each);
        heap.collect_young();
        assert_eq!(heap.effective(), kept.len() * each, "only what is alive");
        let su = heap.su_current();
        assert!(su.total >= 4 * su.effective, "one object in eight keeps its block: {su:?}");
        heap.collect();
        assert_eq!(heap.effective(), kept.len() * each, "moving objects changes nothing");
        drop(kept);
        heap.shrink();
        assert_eq!((heap.effective(), heap.su_current().effective), (0, 0));
    });
}

#[test]
fn large_objects_count_in_both_until_they_die() {
    Heap::numbered(THREADS, 3, |mut heap| {
        heap.scope(|s| {
            let _ = s.alloc_tail(Words([0; 64]), 4 * SU, |t| t.fill(MaybeUninit::new(0)));
            assert_eq!(s.su_current(), SuUsage { total: 5, effective: 5 });
        });
        heap.collect();
        assert_eq!(heap.su_current(), SuUsage::default());
    });
}

#[test]
fn shared_scopes_count_what_every_thread_made() {
    Heap::numbered(THREADS, 4, |mut heap| {
        let each = heap.scope(|s| {
            fill(s, 1, |_| false);
            s.effective()
        });
        std::thread::scope(|t| {
            for _ in 0..4 {
                t.spawn(|| heap.scope_shared(|s| drop(fill(s, 5_000, |_| false))));
            }
        });
        assert_eq!(heap.effective(), 20_001 * each);
        heap.collect();
        assert_eq!(heap.effective(), 0);
    });
}

#[test]
fn rising_is_told_once_per_crossing() {
    Heap::numbered(THREADS, 5, |mut heap| {
        let mut told = watched(&mut heap, 7, SuMeasure::Total, SuEdge::Rising, 3);
        let base = heap.charge_external(2 * SU);
        assert!(totals(&mut told).is_empty(), "two units are below three");
        let third = heap.charge_external(1);
        let more = heap.charge_external(SU);
        assert_eq!(totals(&mut told), [3], "at the level, and not again above it");
        assert_eq!(told.events()[0].watch, 7);
        drop((third, more));
        heap.sweep_concurrently();
        assert_eq!(totals(&mut told), [3], "falling is not rising");
        let _again = heap.charge_external(5 * SU);
        assert_eq!(totals(&mut told), [3, 7], "it stays armed");
        drop(base);
    });
}

#[test]
fn falling_is_told_once_per_crossing() {
    Heap::numbered(THREADS, 6, |mut heap| {
        let mut told = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Falling, 3);
        let two = heap.charge_external(2 * SU);
        heap.sweep_concurrently();
        assert!(totals(&mut told).is_empty(), "it was never at the level");
        let more = heap.charge_external(2 * SU);
        assert!(totals(&mut told).is_empty(), "rising is not falling");
        drop(more);
        heap.sweep_concurrently();
        heap.sweep_concurrently();
        assert_eq!(totals(&mut told), [2]);
        drop(two);
        heap.sweep_concurrently();
        assert_eq!(totals(&mut told), [2], "already below");
    });
}

#[test]
fn a_collection_makes_usage_fall() {
    Heap::numbered(THREADS, 7, |mut heap| {
        let mut total = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Falling, 20);
        let mut effective = watched(&mut heap, 1, SuMeasure::Effective, SuEdge::Falling, 20);
        let mut rising = watched(&mut heap, 2, SuMeasure::Effective, SuEdge::Rising, 20);
        heap.scope(|s| drop(fill(s, 40_000, |_| false)));
        assert_eq!(rising.events().len(), 1, "blocks taken inside a scope are seen");
        assert!(total.events().is_empty() && effective.events().is_empty());
        heap.collect();
        assert_eq!(effective.events().len(), 1, "the garbage is gone");
        heap.shrink();
        assert_eq!(total.events().len(), 1, "and its blocks");
    });
}

#[cfg(feature = "std")]
#[test]
fn growth_is_told_when_it_is_fast() {
    Heap::numbered(THREADS, 8, |mut heap| {
        let _idle = heap.charge_external(10 * SU);
        let mut told = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Growth { within: LONG }, 4);
        let _a = heap.charge_external(3 * SU);
        assert!(totals(&mut told).is_empty(), "what was there before is no growth, and three are not four");
        let _b = heap.charge_external(SU);
        assert_eq!(totals(&mut told), [14]);
        let _c = heap.charge_external(3 * SU);
        assert_eq!(totals(&mut told), [14], "measured from the last call");
        let _d = heap.charge_external(9 * SU);
        assert_eq!(totals(&mut told), [14, 26], "one call however much it grew");
    });
}

#[cfg(feature = "std")]
#[test]
fn slow_growth_and_one_big_step_after_a_pause() {
    const WITHIN: Duration = Duration::from_millis(16);
    Heap::numbered(THREADS, 9, |mut heap| {
        let mut told = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Growth { within: WITHIN }, 4);
        let mut held = Vec::new();
        for _ in 0..5 {
            held.push(heap.charge_external(2 * SU));
            std::thread::sleep(WITHIN * 2);
        }
        assert!(totals(&mut told).is_empty(), "ten units, but never four in the time");
        held.push(heap.charge_external(4 * SU));
        assert_eq!(totals(&mut told), [14], "measured from what it was before the pause");
    });
}

#[test]
fn levels_move_and_hooks_are_replaced_and_turned_off() {
    Heap::numbered(THREADS, 10, |mut heap| {
        let mut first = watched(&mut heap, 1, SuMeasure::Total, SuEdge::Rising, 2);
        let mut other = watched(&mut heap, 2, SuMeasure::Total, SuEdge::Rising, 2);
        let mut second = watched(&mut heap, 1, SuMeasure::Total, SuEdge::Rising, 2);
        assert_eq!(first.told.try_recv(), Err(TryRecvError::Disconnected), "the hook replaced is dropped");
        let _a = heap.charge_external(2 * SU);
        assert_eq!((totals(&mut first), totals(&mut second), totals(&mut other)), (vec![], vec![2], vec![2]));
        heap.scope(|s| {
            assert!(s.set_su_level(1, 0, Some(level(4))));
            assert!(s.set_su_level(2, 0, None));
            assert!(!s.set_su_level(3, 0, None), "there is no third");
            let _b = s.charge_external(SU);
            assert_eq!(totals(&mut second), [2], "three are below the new level");
            let _c = s.charge_external(SU);
            assert_eq!((totals(&mut second), totals(&mut other)), (vec![2, 4], vec![2]));
        });
    });
}

#[cfg(feature = "std")]
#[test]
fn threads_that_cross_together_make_one_call() {
    Heap::numbered(THREADS, 11, |mut heap| {
        let calls = Arc::new(AtomicUsize::new(0));
        for (watch, edge) in [SuEdge::Rising, SuEdge::Growth { within: LONG }].into_iter().enumerate() {
            let calls = Arc::clone(&calls);
            let trigger = SuTrigger { measure: SuMeasure::Total, edge };
            heap.watch_su(u32::try_from(watch).unwrap(), trigger, &[level(8)], move |_| _ = calls.fetch_add(1, Ordering::Relaxed));
        }
        let held: Vec<_> = std::thread::scope(|t| {
            let made: Vec<_> = (0..8).map(|_| t.spawn(|| heap.charge_external(SU))).collect();
            made.into_iter().map(|m| m.join().unwrap()).collect()
        });
        assert_eq!((held.len(), calls.load(Ordering::Relaxed)), (8, 2));
    });
}

/// Hooks may borrow what outlives the heap, and are dropped with it.
#[test]
fn hooks_own_what_they_captured() {
    let held = Arc::new(());
    Heap::numbered(THREADS, 12, |mut heap| {
        let kept = Arc::clone(&held);
        let trigger = SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising };
        heap.watch_su(0, trigger, &[level(1)], move |_| assert_eq!(Arc::strong_count(&kept), 2));
        let _one = heap.charge_external(1);
        assert_eq!(Arc::strong_count(&held), 2);
    });
    assert_eq!(Arc::strong_count(&held), 1);
}

/// Keeps 32 units, collects (young, or up to the lazy sweep of a full collection), and makes 32 more under a level of 48.
fn rising_after(young: bool) {
    Heap::numbered(THREADS, 13, |mut heap| {
        let objects = |s: &Scope<'_, '_>, su: usize| su * SU / s.effective();
        let count = heap.scope(|s| {
            fill(s, 1, |_| false);
            objects(s, 32)
        });
        let old = heap.scope(|s| fill(s, count, |_| true));
        heap.collect();
        if young {
            heap.collect_young();
        } else {
            heap.finish_marking();
        }
        let mut told = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Rising, 48);
        let new = heap.scope(|s| fill(s, count, |_| true));
        assert_eq!(told.events().len(), 1, "what was kept from before the collection still counts");
        drop((old, new));
    });
}

#[test]
fn rising_after_a_young_collection() {
    rising_after(true);
}

#[test]
fn rising_while_sweeping_lazily() {
    rising_after(false);
}

#[test]
fn a_large_object_rises_too() {
    Heap::numbered(THREADS, 14, |mut heap| {
        let mut told = watched(&mut heap, 0, SuMeasure::Total, SuEdge::Rising, 16);
        heap.scope(|s| {
            let _ = s.alloc_tail(Words([0; 64]), 8 * SU, |t| t.fill(MaybeUninit::new(0)));
            assert_eq!(told.events(), []);
            let _ = s.alloc_tail(Words([0; 64]), 8 * SU, |t| t.fill(MaybeUninit::new(0)));
        });
        assert_eq!(told.events().len(), 1);
    });
}

#[test]
fn total_drops_when_blocks_go_back() {
    Heap::numbered(THREADS, 15, |mut heap| {
        heap.scope(|s| drop(fill(s, 40_000, |_| false)));
        let before = heap.su_current().total;
        heap.shrink();
        assert!(heap.su_current().total < before / 4, "the garbage's blocks went back: {:?} of {before}", heap.su_current());
    });
}

/// Sets a hook with `levels` that records which level was told, and at which units it was.
fn leveled(heap: &mut Heap<'_>, edge: SuEdge, levels: &[usize]) -> Receiver<(usize, usize)> {
    let (tell, told) = channel();
    let levels: Vec<_> = levels.iter().map(|&su| level(su)).collect();
    heap.watch_su(0, SuTrigger { measure: SuMeasure::Total, edge }, &levels, move |e| tell.send((e.level, e.su)).unwrap());
    told
}

fn take<T>(told: &Receiver<T>) -> Vec<T> {
    told.try_iter().collect()
}

#[test]
fn each_level_of_a_hook_is_told_apart() {
    Heap::numbered(THREADS, 16, |mut heap| {
        let told = leveled(&mut heap, SuEdge::Rising, &[2, 4, 8]);
        let one = heap.charge_external(SU);
        assert_eq!(take(&told), [], "below all of them");
        let two = heap.charge_external(SU);
        assert_eq!(take(&told), [(0, 2)]);
        let rest = heap.charge_external(7 * SU);
        assert_eq!(take(&told), [(1, 4), (2, 8)], "both passed at once, and the first not again");
        drop(rest);
        heap.sweep_concurrently();
        let _again = heap.charge_external(3 * SU);
        assert_eq!(take(&told), [(1, 4)], "only the one usage was below");
        drop((one, two));
    });
}

#[cfg(feature = "std")]
#[test]
fn levels_fall_and_grow_apart_too() {
    Heap::numbered(THREADS, 17, |mut heap| {
        let falling = leveled(&mut heap, SuEdge::Falling, &[6, 3]);
        let mut charge = heap.charge_external(7 * SU);
        charge.release(3 * SU);
        heap.sweep_concurrently();
        assert_eq!(take(&falling), [(0, 6)]);
        charge.release(2 * SU);
        heap.sweep_concurrently();
        assert_eq!(take(&falling), [(1, 3)]);

        let growing = leveled(&mut heap, SuEdge::Growth { within: LONG }, &[2, 5]);
        let _a = heap.charge_external(3 * SU);
        assert_eq!(take(&growing), [(0, 2)]);
        let _b = heap.charge_external(2 * SU);
        assert_eq!(take(&growing), [(0, 2), (1, 5)], "each measures from its own last call");
    });
}

#[test]
fn one_level_moves_and_the_others_stay() {
    Heap::numbered(THREADS, 18, |mut heap| {
        let told = leveled(&mut heap, SuEdge::Rising, &[2, 4]);
        let _a = heap.charge_external(2 * SU);
        assert_eq!(take(&told), [(0, 2)]);
        assert!(heap.set_su_level(0, 1, Some(level(6))));
        assert!(!heap.set_su_level(0, 2, Some(level(6))), "there is no third level");
        let _b = heap.charge_external(3 * SU);
        assert_eq!(take(&told), [], "five are below six, and the first level did not start anew");
        assert!(heap.set_su_level(0, 1, None));
        let _c = heap.charge_external(4 * SU);
        assert_eq!(take(&told), [], "off");
        assert!(heap.set_su_level(0, 1, Some(level(6))));
        let _d = heap.charge_external(1);
        assert_eq!(take(&told), [(1, 6)], "on again, and usage is there already");
        let none = leveled(&mut heap, SuEdge::Rising, &[]);
        let _e = heap.charge_external(SU);
        assert_eq!(take(&none), [], "no levels, no calls");
    });
}

#[test]
fn a_hook_taken_away_is_dropped_and_silent() {
    Heap::numbered(THREADS, 19, |mut heap| {
        let mut gone = watched(&mut heap, 1, SuMeasure::Total, SuEdge::Rising, 2);
        let mut stays = watched(&mut heap, 2, SuMeasure::Total, SuEdge::Rising, 2);
        assert!(heap.unwatch_su(1));
        assert_eq!(gone.told.try_recv(), Err(TryRecvError::Disconnected), "with what it captured");
        assert!(!heap.unwatch_su(1), "it is gone already");
        assert!(!heap.unwatch_su(9), "there never was one");
        assert!(!heap.set_su_level(1, 0, Some(level(1))), "and has no levels");
        let _a = heap.charge_external(2 * SU);
        assert_eq!((totals(&mut gone), totals(&mut stays)), (vec![], vec![2]));
        let mut back = watched(&mut heap, 1, SuMeasure::Total, SuEdge::Rising, 2);
        let _b = heap.charge_external(1);
        assert_eq!(totals(&mut back), [3], "the number can be used again");
    });
}
