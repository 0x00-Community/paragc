//! Ephemeron tables ([`Ephemerons`]): an entry's value is reachable only while its key is reachable some other way.
use std::cell::UnsafeCell;
use std::num::NonZeroUsize;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use paragc::{CollectionKind, Ephemerons, Heap, Scope, ScopeGlobal, ScopeLocal, Slot, Trace, Tracer, YoungEvacuation, brand};

const THREADS: NonZeroUsize = NonZeroUsize::new(if cfg!(miri) { 2 } else { 4 }).unwrap();

/// Records its node's death (no ScopeLocal, so it may have Drop).
struct Tag {
    id: usize,
    dead: Arc<Vec<AtomicBool>>,
}

impl Drop for Tag {
    fn drop(&mut self) {
        assert!(!self.dead[self.id].swap(true, Ordering::Relaxed), "node {} finalized twice", self.id);
    }
}

// SAFETY: no ScopeLocal
unsafe impl Trace for Tag {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

#[derive(Trace)]
struct Node<'heap, 'scope> {
    id: usize,
    tag: Tag,
    out: Vec<Slot<'heap, 'scope, Node<'heap, 'scope>>>,
    map: Slot<'heap, 'scope, Map<'heap, 'scope>>,
}

brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

type Gc<'heap, 'scope, T> = ScopeLocal<'heap, 'scope, T>;

/// The entries, outside the heap (as a boxed table in an embedder's object)
struct Table<'heap, 'scope> {
    entries: Vec<Option<(Gc<'heap, 'scope, Node<'heap, 'scope>>, Gc<'heap, 'scope, Node<'heap, 'scope>>)>>,
}

// SAFETY: live / dead touch only their entry; the box neither moves nor is freed while its map is alive
unsafe impl Ephemerons for Table<'_, '_> {
    fn live(&mut self, entry: u32, t: &mut Tracer<'_>) {
        let me = NonNull::from(&mut *self);
        let (k, v) = self.entries[entry as usize].as_mut().expect("a pending entry exists");
        assert!(t.weak_key_relocate(me, entry, k), "live is called once the key is reached");
        t.weak_value_relocate(v);
    }

    fn dead(&mut self, entry: u32) {
        self.entries[entry as usize] = None;
    }
}

struct Shared<T>(UnsafeCell<T>);

// SAFETY: changed only by one mutator inside a scope (tests) or by the collector in a pause
unsafe impl<T: Send> Sync for Shared<T> {}

struct Map<'heap, 'scope> {
    table: Box<Shared<Table<'heap, 'scope>>>,
}

brand!(MapB = for<'heap, 'scope> Map<'heap, 'scope>);

impl<'heap, 'scope> Map<'heap, 'scope> {
    fn table(&self) -> NonNull<Table<'heap, 'scope>> {
        NonNull::new(self.table.0.get()).expect("boxed")
    }

    /// The entries as (key id, value id)
    fn ids(&self) -> Vec<Option<(usize, usize)>> {
        // SAFETY: read inside a scope, no collection meanwhile
        unsafe { self.table().as_ref() }.entries.iter().map(|e| e.as_ref().map(|(k, v)| (k.id, v.id))).collect()
    }
}

// SAFETY: every entry goes through weak_key / weak_value
unsafe impl Trace for Map<'_, '_> {
    fn trace(&self, t: &mut Tracer<'_>) {
        let table = self.table();
        // SAFETY: the collector holds the table alone during tracing
        for (i, e) in unsafe { table.as_ref() }.entries.iter().enumerate() {
            if let Some((k, v)) = e
                && t.weak_key(table, u32::try_from(i).expect("small"), k)
            {
                t.weak_value(v);
            }
        }
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        let table = self.table();
        // SAFETY: as above; the entries are reached through the same pointer handed to weak_key_relocate
        let n = unsafe { table.as_ref() }.entries.len();
        for i in 0..n {
            // SAFETY: as above
            if let Some((k, v)) = unsafe { &mut (&mut (*table.as_ptr()).entries)[i] }
                && t.weak_key_relocate(table, u32::try_from(i).expect("small"), k)
            {
                t.weak_value_relocate(v);
            }
        }
    }
}

struct World {
    dead: Arc<Vec<AtomicBool>>,
    next: usize,
}

impl World {
    fn new(n: usize) -> Self {
        Self { dead: Arc::new((0..n).map(|_| AtomicBool::new(false)).collect()), next: 0 }
    }

    fn node<'h, 's>(&mut self, m: &'s Scope<'h, '_>, out: usize) -> Gc<'h, 's, Node<'h, 's>> {
        let id = self.next;
        self.next += 1;
        m.alloc(Node { id, tag: Tag { id, dead: self.dead.clone() }, out: (0..out).map(|_| Slot::default()).collect(), map: Slot::default() })
    }

    fn dead(&self, id: usize) -> bool {
        self.dead[id].load(Ordering::Relaxed)
    }

    fn dead_count(&self) -> usize {
        self.dead.iter().filter(|d| d.load(Ordering::Relaxed)).count()
    }
}

fn map<'h, 's>(m: &'s Scope<'h, '_>) -> Gc<'h, 's, Map<'h, 's>> {
    m.alloc(Map { table: Box::new(Shared(UnsafeCell::new(Table { entries: Vec::new() }))) })
}

/// Add an entry, sticking key and value (as an embedder does when storing them)
fn insert<'h, 's>(m: &'s Scope<'h, '_>, map: Gc<'h, 's, Map<'h, 's>>, k: Gc<'h, 's, Node<'h, 's>>, v: Gc<'h, 's, Node<'h, 's>>) {
    m.stick(k);
    m.stick(v);
    // SAFETY: the only mutator, inside a scope
    unsafe { &mut *map.table().as_ptr() }.entries.push(Some((k, v)));
}

fn ids<'h>(heap: &Heap<'h>, map: &ScopeGlobal<'h, 'h, MapB>) -> Vec<Option<(usize, usize)>> {
    heap.scope_shared(|m| m.scope_in(map).ids())
}

/// A value pointing back at its own key: the entry keeps neither, so the pair dies with the key's last outside reference
#[test]
fn own_key_cycle_dies_in_full_collections() {
    let mut world = World::new(4);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 1) };
    let (table, keep) = heap.scope_shared(|m| {
        let t = map(m);
        let mut keys = Vec::new();
        for _ in 0..2 {
            let k = world.node(m, 0);
            let v = world.node(m, 1);
            v.out[0].set(m, Some(k));
            insert(m, t, k, v);
            keys.push(k);
        }
        (m.global::<MapB>(t), m.global::<NodeB>(keys[1]))
    });
    heap.collect();
    assert!(world.dead(0) && world.dead(1), "the unreferenced key and its value die");
    assert!(!world.dead(2) && !world.dead(3), "the referenced key keeps its value");
    assert_eq!(ids(&heap, &table), [None, Some((2, 3))]);
    assert_eq!(heap.last_collection(), Some(CollectionKind::Full));
    drop(keep);
    heap.collect();
    assert_eq!(world.dead_count(), 4);
    assert_eq!(ids(&heap, &table), [None, None]);
}

/// Young collections (all three modes) with a young table: a young key reached from a root keeps its (possibly moved) value, an unreferenced young key loses its entry
#[test]
fn young_tables_in_young_collections() {
    for mode in [YoungEvacuation::Off, YoungEvacuation::SkipRemembered, YoungEvacuation::Full] {
        let mut world = World::new(6);
        let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 2) };
        heap.set_young_evacuation(mode);
        heap.collect();
        let (table, keep) = heap.scope_shared(|m| {
            let t = map(m);
            let mut keep = None;
            for i in 0..3 {
                let k = world.node(m, 0);
                let v = world.node(m, 1);
                v.out[0].set(m, Some(k));
                insert(m, t, k, v);
                if i == 1 {
                    keep = Some(m.global::<NodeB>(k));
                }
            }
            (m.global::<MapB>(t), keep.expect("set"))
        });
        heap.collect_young();
        assert_eq!(heap.last_collection(), Some(CollectionKind::Young));
        assert_eq!(ids(&heap, &table), [None, Some((2, 3)), None], "{mode:?}");
        assert_eq!(world.dead_count(), 4, "{mode:?}");
        // The entry's key is the object the root holds (rewritten if it moved), and the value still points at it
        heap.scope_shared(|m| {
            let k = m.scope_in(&keep);
            let t = m.scope_in(&table);
            // SAFETY: read in the scope
            let (ek, ev) = unsafe { t.table().as_ref() }.entries[1].expect("live");
            assert_eq!(ek.as_ptr(), k.as_ptr(), "{mode:?}");
            assert_eq!(ev.out[0].get().map(ScopeLocal::as_ptr), Some(k.as_ptr()), "{mode:?}");
        });
        drop(keep);
        heap.collect();
        assert_eq!(world.dead_count(), 6, "{mode:?}");
    }
}

/// An old table: young collections do not trace it, so its entries stay (keys and values stuck, not released by count); a full collection clears the dead ones
#[test]
fn old_tables_wait_for_full_collections() {
    let mut world = World::new(5);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 3) };
    // The keys hang from a holder (a counted reference), not from a root
    let (table, holder) = heap.scope_shared(|m| {
        let t = map(m);
        let holder = world.node(m, 2);
        for slot in &holder.out {
            let k = world.node(m, 0);
            let v = world.node(m, 0);
            insert(m, t, k, v);
            slot.set(m, Some(k));
        }
        (m.global::<MapB>(t), m.global::<NodeB>(holder))
    });
    heap.collect();
    heap.collect();
    heap.scope_shared(|m| m.scope_in(&holder).out[0].set(m, None));
    heap.collect_young();
    heap.collect_young();
    assert_eq!(world.dead_count(), 0, "stuck keys are not released by count");
    assert_eq!(ids(&heap, &table), [Some((1, 2)), Some((3, 4))]);
    heap.collect();
    assert!(world.dead(1) && world.dead(2));
    assert_eq!(ids(&heap, &table), [None, Some((3, 4))]);
    drop(holder);
    heap.collect();
    assert_eq!(world.dead_count(), 5);
}

/// k0 is a root; entry i maps k_i to a value pointing at k_(i+1): each pass of the fixpoint reaches one more key. Inserted in reverse so a single scan resolves nothing
fn chain<'h>(heap: &Heap<'h>, world: &mut World, links: usize, garbage: usize) -> (ScopeGlobal<'h, 'h, MapB>, ScopeGlobal<'h, 'h, NodeB>, Vec<usize>) {
    heap.scope_shared(|m| {
        let tab = map(m);
        // Keys and values are made among the garbage, so evacuation moves both
        let mut next = world.node(m, 0);
        let mut values = Vec::new();
        for _ in 0..links {
            let k = world.node(m, 0);
            let v = world.node(m, 1);
            v.out[0].set(m, Some(next));
            values.push(v.id);
            insert(m, tab, k, v);
            for _ in 0..garbage {
                world.node(m, 0);
            }
            next = k;
        }
        (m.global::<MapB>(tab), m.global::<NodeB>(next), values)
    })
}

#[test]
fn chains_need_one_pass_per_link() {
    const N: usize = if cfg!(miri) { 20 } else { 500 };
    let mut world = World::new(2 * N + 1);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 4) };
    let (table, first, values) = chain(&heap, &mut world, N, 0);
    heap.collect();
    assert_eq!(world.dead_count(), 0, "every link is reachable from the head");
    assert!(values.iter().all(|&v| !world.dead(v)));
    assert!(ids(&heap, &table).iter().all(Option::is_some));
    drop(first);
    heap.collect();
    assert_eq!(world.dead_count(), 2 * N + 1, "the chain dies with its head");
    assert!(ids(&heap, &table).iter().all(Option::is_none));
}

/// The same chain among garbage: the full collection evacuates sparse blocks, so later passes move objects with the reused copy buffers
#[test]
fn chains_under_evacuation() {
    const N: usize = if cfg!(miri) { 20 } else { 300 };
    // Enough for the few sparse blocks it takes to evacuate at all
    const GARBAGE: usize = if cfg!(miri) { 100 } else { 60 };
    let mut world = World::new(2 * N + 1 + N * GARBAGE);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 5) };
    let (table, first, _) = chain(&heap, &mut world, N, GARBAGE);
    heap.collect();
    assert_eq!(world.dead_count(), N * GARBAGE);
    let before: Vec<usize> = heap.scope_shared(|m| unsafe { m.scope_in(&table).table().as_ref() }.entries.iter().flatten().map(|(k, _)| k.as_ptr().addr()).collect());
    heap.collect();
    assert!(heap.stats().evacuated_blocks > 0, "sparse blocks were not evacuated: {:?}", heap.stats());
    heap.scope_shared(|m| {
        let t = m.scope_in(&table);
        // SAFETY: read in the scope
        let entries = &unsafe { t.table().as_ref() }.entries;
        let after: Vec<usize> = entries.iter().flatten().map(|(k, _)| k.as_ptr().addr()).collect();
        assert!(before.iter().zip(&after).any(|(b, a)| b != a), "no key moved");
        // Every value points at the key of the next link (entries were inserted from the last link back)
        for pair in entries.windows(2) {
            let (Some((k, _)), Some((_, v))) = (&pair[0], &pair[1]) else { panic!("entries alive") };
            assert_eq!(v.out[0].get().map(ScopeLocal::as_ptr), Some(k.as_ptr()));
        }
        assert_eq!(entries.last().and_then(|e| e.as_ref()).map(|(k, _)| k.as_ptr()), Some(m.scope_in(&first).as_ptr()));
    });
    drop(first);
    heap.collect();
    assert_eq!(world.dead_count(), 2 * N + 1 + N * GARBAGE);
}

/// Tables inside values: map1's value holds map2, whose value holds map3; each level lives only while its key does
#[test]
fn nested_tables_die_level_by_level() {
    let mut world = World::new(9);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 6) };
    let (top, keys) = heap.scope_shared(|m| {
        let maps = [map(m), map(m), map(m)];
        let mut keys = Vec::new();
        for level in 0..3 {
            let k = world.node(m, 0);
            let v = world.node(m, 0);
            if level < 2 {
                v.map.set(m, Some(maps[level + 1]));
            }
            insert(m, maps[level], k, v);
            keys.push(m.global::<NodeB>(k));
            // A node only reachable through the level's value
            let extra = world.node(m, 0);
            insert(m, maps[level], v, extra);
        }
        (m.global::<MapB>(maps[0]), keys)
    });
    heap.collect();
    assert_eq!(world.dead_count(), 0);
    let mut keys = keys.into_iter();
    let k0 = keys.next().expect("level 0");
    let k1 = keys.next().expect("level 1");
    let k2 = keys.next().expect("level 2");
    drop(k2);
    heap.collect();
    assert_eq!(world.dead_count(), 3, "level 2's key, value and extra");
    drop(k1);
    heap.collect();
    assert_eq!(world.dead_count(), 6, "level 1 too");
    drop((top, k0));
    heap.collect();
    assert_eq!(world.dead_count(), 9);
}

/// Tables reached before the calling thread has had its share of marking alone, with work left for the round of all workers after it: the entries left pending in both are settled
#[test]
fn entries_of_the_first_round_are_settled_with_those_of_the_next() {
    const TABLES: usize = if cfg!(miri) { 8 } else { 400 };
    const FILL: usize = if cfg!(miri) { 20 } else { 200 };
    for young in [false, true] {
        let mut world = World::new(1 + TABLES * (3 + FILL));
        let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 20) };
        let (holder, tables) = heap.scope_shared(|m| {
            let holder = world.node(m, TABLES);
            let mut tables = Vec::new();
            for slot in &holder.out {
                let at = world.node(m, FILL);
                let t = map(m);
                let (k, v) = (world.node(m, 0), world.node(m, 0));
                insert(m, t, k, v);
                at.map.set(m, Some(t));
                for fill in &at.out {
                    fill.set(m, Some(world.node(m, 0)));
                }
                slot.set(m, Some(at));
                tables.push(m.weak::<MapB>(t));
            }
            (m.global::<NodeB>(holder), tables)
        });
        if young {
            heap.collect_young();
        } else {
            heap.collect();
        }
        for t in &tables {
            let ids = heap.scope_shared(|m| m.upgrade(t).expect("held by its node").ids());
            assert_eq!(ids, [None], "young {young}");
        }
        assert_eq!(world.dead_count(), 2 * TABLES, "young {young}");
        drop((holder, tables));
    }
}

/// An entry that stays pending while a value traced after it leads to a table with pending entries of its own
#[test]
fn entries_left_by_a_pass_are_settled_with_those_it_finds() {
    const DEEP: usize = 20;
    let mut world = World::new(10 + 2 * DEEP);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 21) };
    // Keys far below roots that come before and after that of the table: one of them is reached after it, whichever way roots are gone through
    let (before, outer, after, inner) = heap.scope_shared(|m| {
        let outer = map(m);
        let mut inner = Vec::new();
        let mut lead = |world: &mut World| {
            let (key, value, within) = (world.node(m, 0), world.node(m, 0), map(m));
            value.map.set(m, Some(within));
            insert(m, outer, key, value);
            insert(m, within, world.node(m, 0), world.node(m, 0));
            inner.push(m.weak::<MapB>(within));
            (0..DEEP).fold(key, |below, _| {
                let above = world.node(m, 1);
                above.out[0].set(m, Some(below));
                above
            })
        };
        let before = m.global::<NodeB>(lead(&mut world));
        insert(m, outer, world.node(m, 0), world.node(m, 0));
        let outer_held = m.global::<MapB>(outer);
        let after = m.global::<NodeB>(lead(&mut world));
        (before, outer_held, after, inner)
    });
    heap.collect();
    assert_eq!(ids(&heap, &outer), [Some((0, 1)), None, Some((6 + DEEP, 7 + DEEP))]);
    for within in &inner {
        assert_eq!(heap.scope_shared(|m| m.upgrade(within).expect("held by the value").ids()), [None]);
    }
    assert_eq!(world.dead_count(), 6);
    drop((before, after));
    heap.collect();
    assert_eq!(world.dead_count(), 10 + 2 * DEEP);
}

/// A table released by count (an old object losing its last counted reference) traces its entries in release mode: nothing pending, and the stuck keys and values are not released by it
#[test]
fn tables_released_by_count() {
    let mut world = World::new(5);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 7) };
    let (holder, key) = heap.scope_shared(|m| {
        let holder = world.node(m, 0);
        let t = map(m);
        holder.map.set(m, Some(t));
        let k = world.node(m, 0);
        let v = world.node(m, 0);
        insert(m, t, k, v);
        let k2 = world.node(m, 0);
        let v2 = world.node(m, 0);
        insert(m, t, k2, v2);
        (m.global::<NodeB>(holder), m.global::<NodeB>(k))
    });
    heap.collect();
    assert!(world.dead(3) && world.dead(4), "the unreferenced key's entry died");
    heap.scope_shared(|m| m.scope_in(&holder).map.set(m, None));
    heap.collect_young();
    heap.collect_young();
    assert_eq!(world.dead_count(), 2, "the value is stuck: the released table does not release it");
    heap.collect();
    assert!(!world.dead(0) && !world.dead(1), "the holder and the rooted key");
    assert!(world.dead(2), "the value died with the table");
    drop((holder, key));
    heap.collect();
    assert_eq!(world.dead_count(), 5);
}

/// Concurrent marking keeps every entry (strong): the cycle dies at the next stop-the-world full collection
#[test]
fn concurrent_marking_keeps_entries() {
    let mut world = World::new(2);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 8) };
    let table = heap.scope_shared(|m| {
        let t = map(m);
        let k = world.node(m, 0);
        let v = world.node(m, 1);
        v.out[0].set(m, Some(k));
        insert(m, t, k, v);
        m.global::<MapB>(t)
    });
    heap.collect();
    assert_eq!(world.dead_count(), 2, "stop-the-world: the cycle dies");
    let mut world = World::new(2);
    heap.scope_shared(|m| {
        let t = m.scope_in(&table);
        let k = world.node(m, 0);
        let v = world.node(m, 1);
        v.out[0].set(m, Some(k));
        insert(m, t, k, v);
    });
    assert!(heap.mark_concurrently());
    heap.collect();
    assert_eq!(world.dead_count(), 0, "concurrent marking keeps entries strongly");
    assert_eq!(ids(&heap, &table), [None, Some((0, 1))]);
    heap.collect();
    assert_eq!(world.dead_count(), 2);
}

/// Keys and values stuck before full collections flip the count parity are stuck again by each full trace: later young collections still do not release them by count
#[test]
fn sticks_survive_parity_flips() {
    let mut world = World::new(3);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 9) };
    let (table, holder) = heap.scope_shared(|m| {
        let t = map(m);
        let holder = world.node(m, 1);
        let k = world.node(m, 0);
        let v = world.node(m, 0);
        insert(m, t, k, v);
        holder.out[0].set(m, Some(k));
        (m.global::<MapB>(t), m.global::<NodeB>(holder))
    });
    for _ in 0..3 {
        heap.collect();
    }
    heap.scope_shared(|m| m.scope_in(&holder).out[0].set(m, None));
    heap.collect_young();
    heap.collect_young();
    assert_eq!(world.dead_count(), 0);
    assert_eq!(ids(&heap, &table), [Some((1, 2))]);
    heap.collect();
    assert_eq!(ids(&heap, &table), [None]);
    assert_eq!(world.dead_count(), 2);
}

#[test]
fn stats_from_a_scope() {
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 10) };
    assert_eq!(heap.last_collection(), None);
    heap.collect_young();
    heap.collect();
    heap.scope_shared(|m| {
        assert_eq!(m.stats().collections, 2);
        assert_eq!(m.stats().young_collections, 1);
        assert_eq!(m.last_collection(), Some(CollectionKind::Full));
    });
}

/// Random graphs (strong edges, several tables, random roots) against a naive fixpoint: after a full collection exactly the nodes the oracle reaches are alive, and every
/// entry whose key is alive is kept while the others are removed. 8 collector threads.
#[test]
fn random_graphs_match_a_naive_fixpoint() {
    const NODES: usize = if cfg!(miri) { 60 } else { 3_000 };
    const MAPS: usize = 4;
    const OUT: usize = 2;
    const SEEDS: u64 = if cfg!(miri) { 2 } else { 12 };
    for seed in 1..=SEEDS {
        let mut rng = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut next = move |n: usize| {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            usize::try_from(rng % n as u64).expect("small")
        };
        let mut world = World::new(NODES + 1);
        let mut heap = unsafe { Heap::numbered_unchecked(NonZeroUsize::new(if cfg!(miri) { 2 } else { 8 }).unwrap(), 90) };
        // Strong edges (sparse, so tables matter), entries, roots
        let mut edges: Vec<Vec<usize>> = vec![Vec::new(); NODES];
        for out in &mut edges {
            for _ in 0..OUT {
                if next(4) == 0 {
                    out.push(next(NODES));
                }
            }
        }
        let entries: Vec<Vec<(usize, usize)>> = (0..MAPS).map(|_| (0..NODES / 2).map(|_| (next(NODES), next(NODES))).collect()).collect();
        let roots: Vec<usize> = (0..NODES / 40).map(|_| next(NODES)).collect();
        // Node 0 owns the tables (the map slots hang from nodes 0..MAPS, each table in the node of its index)
        let (rooted, tables) = heap.scope_shared(|m| {
            let nodes: Vec<_> = (0..NODES).map(|_| world.node(m, OUT)).collect();
            for (i, out) in edges.iter().enumerate() {
                for (j, &to) in out.iter().enumerate() {
                    nodes[i].out[j].set(m, Some(nodes[to]));
                }
            }
            let tables: Vec<_> = (0..MAPS)
                .map(|t| {
                    let tab = map(m);
                    nodes[t].map.set(m, Some(tab));
                    for &(k, v) in &entries[t] {
                        insert(m, tab, nodes[k], nodes[v]);
                    }
                    m.global::<MapB>(tab)
                })
                .collect();
            (roots.iter().map(|&r| m.global::<NodeB>(nodes[r])).collect::<Vec<_>>(), tables)
        });
        // Tables are roots here (globals) so every entry is decided by its key alone
        let mut alive = vec![false; NODES];
        let mut stack: Vec<usize> = roots.clone();
        loop {
            while let Some(n) = stack.pop() {
                if !std::mem::replace(&mut alive[n], true) {
                    stack.extend(&edges[n]);
                }
            }
            for table in &entries {
                for &(k, v) in table {
                    if alive[k] && !alive[v] {
                        stack.push(v);
                    }
                }
            }
            if stack.is_empty() {
                break;
            }
        }
        heap.collect();
        for (n, &a) in alive.iter().enumerate() {
            assert_eq!(!world.dead(n), a, "seed {seed}: node {n}");
        }
        for (t, table) in tables.iter().enumerate() {
            let got = ids(&heap, table);
            let want: Vec<_> = entries[t].iter().map(|&(k, v)| alive[k].then_some((k, v))).collect();
            assert_eq!(got, want, "seed {seed}: table {t}");
        }
        drop((rooted, tables));
        heap.collect();
        assert_eq!(world.dead_count(), NODES, "seed {seed}");
    }
}

/// What `Tracer::young` said each time a probe was traced: [young, not young]
static PROBED: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];

struct Probe;

// SAFETY: no ScopeLocal
unsafe impl Trace for Probe {
    fn trace(&self, t: &mut Tracer<'_>) {
        PROBED[usize::from(!t.young())].fetch_add(1, Ordering::Relaxed);
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        self.trace(t);
    }
}

#[derive(Trace)]
struct Probed<'heap, 'scope> {
    probe: Slot<'heap, 'scope, Probe>,
}

brand!(ProbedB = for<'heap, 'scope> Probed<'heap, 'scope>);

/// Tracer::young: true when a young collection traces a young object, false in full collections and when releasing by count
#[test]
fn tracer_reports_young() {
    let probed = || PROBED.each_ref().map(|n| n.load(Ordering::Relaxed));
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 11) };
    heap.collect();
    let holder = heap.scope_shared(|m| {
        let h = m.alloc(Probed { probe: Slot::default() });
        h.probe.set(m, Some(m.alloc(Probe)));
        m.global::<ProbedB>(h)
    });
    heap.collect_young();
    assert_eq!(probed(), [1, 0], "a young collection traced the young probe");
    heap.collect_young();
    assert_eq!(probed(), [1, 0], "old objects are not traced again by young collections");
    heap.collect();
    assert_eq!(probed(), [1, 1], "a full collection traces everything");
    heap.scope_shared(|m| m.scope_in(&holder).probe.set(m, None));
    heap.collect_young();
    heap.collect_young();
    assert_eq!(probed(), [1, 2], "release by count is not a young trace");
}

/// Young collections do not stick: a young table's keys rely on the sticks made at insert (the count parity flips only in full collections), so dropping the last counted
/// reference to a key does not release it by count while its entry exists
#[test]
fn young_collections_rely_on_insert_sticks() {
    let mut world = World::new(3);
    let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 12) };
    heap.collect();
    let (table, holder) = heap.scope_shared(|m| {
        let t = map(m);
        let holder = world.node(m, 1);
        let k = world.node(m, 0);
        let v = world.node(m, 0);
        insert(m, t, k, v);
        holder.out[0].set(m, Some(k));
        (m.global::<MapB>(t), m.global::<NodeB>(holder))
    });
    heap.collect_young();
    heap.collect_young();
    heap.scope_shared(|m| m.scope_in(&holder).out[0].set(m, None));
    heap.collect_young();
    heap.collect_young();
    assert_eq!(world.dead_count(), 0, "the key and value are stuck since insert");
    assert_eq!(ids(&heap, &table), [Some((1, 2))]);
    heap.collect();
    assert_eq!(ids(&heap, &table), [None]);
    assert_eq!(world.dead_count(), 2);
}

/// A container whose entries move into a new holder object after every collection (as an embedder's copy-on-write cell does) and that, in young collections,
/// traces only the entries added since the previous collection
struct Bag<'heap, 'scope> {
    items: Box<Shared<Vec<Gc<'heap, 'scope, Node<'heap, 'scope>>>>>,
    /// Entries before this index existed at the previous collection
    old: usize,
}

brand!(BagB = for<'heap, 'scope> Bag<'heap, 'scope>);

// SAFETY: every entry is traced except, in young collections, the old ones (which young collections need no edge to, and whose counts stay with them)
unsafe impl Trace for Bag<'_, '_> {
    fn trace(&self, t: &mut Tracer<'_>) {
        // SAFETY: changed only by the mutator in a scope, read here in a pause
        let items = unsafe { &*self.items.0.get() };
        let from = if t.young() { self.old.min(items.len()) } else { 0 };
        for x in &items[from..] {
            x.trace(t);
        }
    }

    fn relocate(&mut self, t: &mut Tracer<'_>) {
        let from = if t.young() { self.old } else { 0 };
        let items = self.items.0.get_mut();
        let from = from.min(items.len());
        for x in &mut items[from..] {
            x.relocate(t);
        }
    }
}

#[derive(Trace)]
struct BagHolder<'heap, 'scope> {
    bag: Slot<'heap, 'scope, Bag<'heap, 'scope>>,
}

brand!(BagHolderB = for<'heap, 'scope> BagHolder<'heap, 'scope>);

/// Old objects skipped by several young collections in a row (never traced again after the first) stay alive and in place: they are only held by the container,
/// so a wrong count or a missed mark would free them. A full collection in between traces everything; all die with the container.
#[test]
fn old_objects_skipped_by_young_collections_stay() {
    const ROUNDS: usize = 12;
    const PER_ROUND: usize = if cfg!(miri) { 20 } else { 2_000 };
    for mode in [YoungEvacuation::Off, YoungEvacuation::SkipRemembered, YoungEvacuation::Full] {
        let mut world = World::new(ROUNDS * PER_ROUND);
        let mut heap = unsafe { Heap::numbered_unchecked(THREADS, 13) };
        heap.set_young_evacuation(mode);
        heap.collect();
        let holder = heap.scope_shared(|m| m.global::<BagHolderB>(m.alloc(BagHolder { bag: Slot::default() })));
        let mut addrs: Vec<usize> = Vec::new();
        for round in 0..ROUNDS {
            heap.scope_shared(|m| {
                let h = m.scope_in(&holder);
                // Move the entries into a new bag; the old one keeps nothing (and so uncounts nothing when released)
                let items = h.bag.get().map_or_default(|b| core::mem::take(unsafe { &mut *b.items.0.get() }));
                let old = items.len();
                let bag = m.alloc(Bag { items: Box::new(Shared(UnsafeCell::new(items))), old });
                for _ in 0..PER_ROUND {
                    let x = world.node(m, 0);
                    // SAFETY: the only mutator, in a scope
                    unsafe { &mut *bag.items.0.get() }.push(x);
                }
                h.bag.set(m, Some(bag));
            });
            if round == ROUNDS / 2 {
                heap.collect();
            } else {
                heap.collect_young();
            }
            assert_eq!(world.dead_count(), 0, "{mode:?} round {round}: an old entry was freed");
            assert_eq!(heap.last_collection(), Some(if round == ROUNDS / 2 { CollectionKind::Full } else { CollectionKind::Young }));
            // Every entry is the node it was, at the address it had (old ones do not move again)
            let now: Vec<(usize, usize)> = heap.scope_shared(|m| {
                let bag = m.scope_in(&holder).bag.get().expect("set");
                // SAFETY: read in a scope
                unsafe { &*bag.items.0.get() }.iter().map(|x| (x.id, x.as_ptr().addr())).collect()
            });
            assert!(now.iter().enumerate().all(|(i, &(id, _))| id == i), "{mode:?} round {round}: entries out of order");
            let stable = round.saturating_sub(1) * PER_ROUND;
            assert!(addrs.iter().zip(&now).take(stable).all(|(a, &(_, b))| *a == b) || round == ROUNDS / 2, "{mode:?} round {round}: an old object moved in a young collection");
            addrs = now.into_iter().map(|(_, a)| a).collect();
        }
        drop(holder);
        heap.collect();
        assert_eq!(world.dead_count(), ROUNDS * PER_ROUND, "{mode:?}");
    }
}
