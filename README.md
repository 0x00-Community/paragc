<a id="top"></a>
<div align="center">

# paragc

### A parallel garbage collector for Rust.
**Immix-style mark-region heap, many mutator threads at once, concurrent and parallel marking and sweeping. No locks.**

[![Rust](https://img.shields.io/badge/Rust-100%25-orange?style=for-the-badge&logo=rust)](https://www.rust-lang.org)
[![Miri](https://img.shields.io/badge/Miri-clean-success?style=for-the-badge)](#-verification)
[![Lock-free](https://img.shields.io/badge/locks-none-blue?style=for-the-badge)](#-how-it-works)
[![License](https://img.shields.io/badge/License-MIT-brightgreen?style=for-the-badge)](#-license)

[![Heap](https://img.shields.io/badge/heap-mark--region%20%C2%B7%20evacuating-8A2BE2?style=flat-square)](#-how-it-works)
[![Mark](https://img.shields.io/badge/mark-parallel%20%C2%B7%20work%20stealing-262D3A?style=flat-square)](#-how-it-works)
[![std](https://img.shields.io/badge/std-required-283272?style=flat-square)](#-rules)

**🇺🇸 English** · [🇨🇳 简体中文](README.zh-CN.md) · [📖 The paragc book](https://paragc.app238.com)

</div>

---

## ⚡ What is paragc

paragc is **a tracing garbage collector for Rust programs that share one heap across many threads**. Objects live in
32 KiB blocks cut into 256 B lines (the Immix layout); threads bump-allocate into free lines on their own, and a
collection marks and sweeps on every core.

## 🧭 Core principles

These hold for every part of paragc. A design that breaks one of them is rejected, however convenient it is.

1. **Nothing is immortal.** Every object the heap holds is reclaimed once it is unreachable. That includes runtime metadata: a host's shapes, bytecode, type descriptions and caches. There is no permanent space, no "allocate and never free" arena, and no leak by design. If something must keep its address, it gets a space that does not move, and it is still collected.
2. **No locks.** Allocation, collection and coordination between threads use atomics, lock-free structures and parking. Nothing takes a mutex. (Creating and unlinking a `Segment` holds a file lock on its number for a moment; using one does not.)
3. **Exclusion by borrowing.** A stop-the-world collection takes `&mut Heap`, and a `ScopeLocal` cannot leave its `scope`. The borrow checker proves no mutator is inside, so there are no safepoints, no stack scanning and no conservative pinning.
4. **Memory does not belong to a process.** A `Segment` lives as long as its name; processes come, use it and go.

## 🔥 Why it's different

| | |
| --- | --- |
| 🧵 **Many mutators** | `Heap::scope(&self)` runs on any number of threads at once. Each bump-allocates in its own buffer (`Tlab`) and claims whole blocks with one atomic operation. |
| 🔒 **Exclusive by borrowing** | `Heap::collect(&mut self)` cannot overlap a `scope`: the borrow checker is the stop-the-world, so there is no safepoint protocol and no lock. |
| 🌊 **Concurrent marking** | `Heap::mark_concurrently(&self)` marks while mutators keep running (a snapshot-at-the-beginning barrier on `Slot` writes, new objects allocated black). Mutators wait only for a brief handshake at the start. |
| 🧹 **Concurrent sweeping** | `Heap::finish_marking(&mut self)` only finishes marking and hands the blocks to the sweeper; mutators sweep a block themselves when they need one (lazy sweeping) while `Heap::sweep_concurrently(&self)` sweeps the rest on the pool. With both, the pause is just draining the grey queue. Destructors run in parallel on all collector threads by default; `Heap::set_parallel_drop(false)` runs them only on the thread that called the collection / `sweep_concurrently` (finding the dead and recomputing lines stay parallel), for destructors that free memory the mutator thread allocated, where cross-thread frees make the allocator contend. |
| 📐 **Storage units** | A heap knows what it takes, in units of 128 KiB: all it holds, and what its objects use of that. Hooks tell the host when usage rises to a level, falls below one, or grows too fast. [More below](#-storage-units). |
| 📸 **Snapshots** | `Heap::snapshot()` lists what is alive: every object with its Rust type and size, what it holds, the roots, and a shortest path from a root to it (`path_to`), to see where memory went and why it stays. |
| ⏰ **Collection threshold** | `Heap::set_collect_threshold(Some(bytes))` sets how many bytes newly taken since the last collection make one due (by default the growth policy of `collect_if_needed`: live bytes × `GROWTH`). The first block taken or large object made past it calls the `Heap::on_collect_needed` hook once, on the allocating thread, and `Heap::request_collect()` calls it from any thread; every collection arms it again, and `collect_if_needed` uses the same threshold. paragc keeps no safepoints of its own: the hook tells the runtime above, which collects at its next safe point. |
| 🏃 **Parallel collection** | A persistent pool per heap (threads park between collections). Marking: one crossbeam work-stealing deque per worker, stealing in batches. Sweeping, destructors included: blocks handed out in batches to the same workers. |
| 🏷️ **Branded handles** | `ScopeLocal<'heap, 'scope, T>` cannot escape the `scope` closure. `ScopeGlobal<'heap, 'heap, B>` handles carry no lifetime and can be stored anywhere and sent across threads. |
| 🪪 **Handles** | `Scope::alloc_handle` gives a `Handle<'heap, 'scope, T>` that points at an entry of the heap's handle table instead of at the object. Moving the object rewrites only the entry, so the handle, its `==` / `Hash` and `Handle::id` never change (no rehashing, ids can go into generated code); reading costs one extra load. Handles are strong edges stored with no barrier (`HandleSlot`); handled objects are freed by full collections. |
| 🪶 **Weak references** | `Weak<B>` is like `ScopeGlobal<'heap, 'heap, B>` (no lifetime, store it anywhere) but does not keep its object alive: every collection (full, young, concurrent-marking finish, group) clears the ones whose target was not marked, after marking and before sweeping, and moves the rest along with evacuated objects. `Scope::upgrade` gives an `Option<ScopeLocal>`; `Weak::is_cleared` works outside `scope`. |
| 🔣 **Word slots** | `WordSlot<'heap, 'scope>` holds a `u64` the user encodes (NaN-boxed values and the like): words at or above `WORD_POINTER_MIN` (`0xFFF8 << 48`) are pointers whose low 48 bits are an object's data address, and the top 16 bits are the user's own tag, kept as is through evacuation; every other word is plain data. Same barriers, counting and relocation as `Slot`; `word_pointer` decodes a word. |
| 🔗 **References between heaps** | `Far<'heap, 'scope, B>` lets an object in one heap point straight at an object in another heap of the same process: no copy, no indirection. Each heap still collects on its own; `Heap::collect_group` traces several heaps together to reclaim cycles that span them. |
| 🗄️ **Shared memory without an owner** (Linux, macOS) | A `Segment` is a file mapped into every process that opens it (on Linux in `/dev/shm`). It belongs to its path, not to a process: whoever created it may exit or be killed and it stays, until `Segment::unlink`. It appears at its path complete or not at all, and `SegmentSpace::reserve_fixed` maps it at the same address in every process. |
| 📦 **Opportunistic evacuation** | A stop-the-world collection moves the live objects out of sparse blocks while it marks (Immix defragmentation): one pass marks, copies and rewrites every edge. Every block under half live is a candidate, sparsest first, with no block cap; `collect_if_needed` runs a full collection early once blocks exceed "live + one round of allowed allocation" by 1.5×. Concurrent marking never moves anything, so mutators need no read barrier. |
| 🐣 **Young collections** | `Heap::collect_young` traces only objects allocated since the last collection, starting from the roots and the slots the write barrier logged, and sweeps only the blocks allocated into since; old objects are not touched. Surviving young objects move into compact blocks (`YoungEvacuation`, default `SkipRemembered`: objects an old object or another heap's `Far` points at directly are promoted in place, the rest move, and old objects are never written; `Full` also rewrites the remembered slots; `Off` moves nothing). `collect_if_needed` runs young collections and a full one every few rounds (the first stage of LXR-style young-object reclamation). |
| 🔢 **Reference counting** | Old objects carry a small reference count, maintained by the `Slot` write barrier (each slot logged once per round) and settled at young collections. The pause only applies increments and queues the decrements; `sweep_concurrently` frees objects whose count drops to zero on the pool, cascading, while mutators run, and their lines return to the allocator at the next pause. Tracing (a full collection) runs rarely, for cycles and objects whose count overflowed (LXR stages two and three). |
| 🛡️ **Checked at compile time** | `#[derive(Trace)]` rejects `Drop` on traced types, and object data aligned above 8 bytes is a compile error. |

## 🚀 Usage

```rust
use paragc::{Heap, ScopeGlobal, Slot, Trace, brand};

#[derive(Trace)]
struct Node<'heap, 'scope> {
    value: u64,
    next: Slot<'heap, 'scope, Node<'heap, 'scope>>,
}

// A ScopeGlobal has no `'scope`; the brand puts the reading scope's borrow back on
brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);

let threads = std::thread::available_parallelism().unwrap();
let sum = Heap::new(threads, |mut heap| {
    heap.scope(|s| {
        let list: ScopeGlobal<'_, '_, NodeB> = {
            let mut head = None;
            for value in 0..1000 {
                head = Some(s.alloc(Node { value, next: head.into() }));
            }
            s.scope_out(head.unwrap())
        };
        // Collecting borrows the scope mutably: every ScopeLocal is dead now, only roots survive
        s.collect();
        let mut sum = 0;
        let mut cur = Some(s.scope_in(&list));
        while let Some(n) = cur {
            sum += n.value;
            cur = n.next.get();
        }
        sum
    })
});
assert_eq!(sum, 999 * 1000 / 2);
```

## 📐 Storage units

A heap accounts for its memory in **storage units (SU)** of 128 KiB, so a host can sell memory by the unit and hear about it
in time. `heap.su_current()` gives two numbers, worked out at each call and rounded up:

| | What it is | In bytes |
| --- | --- | --- |
| `total` | everything the heap holds: whole blocks with their holes and spares, large objects, bytes charged with `charge_external` or `charge_held` | `heap.used()` |
| `effective` | what its objects take of that, without free space and fragmentation; garbage counts until it is collected | `heap.effective()` |

`heap.watch_su(number, trigger, &levels, hook)` calls a hook on a change in either of them, at each of its levels (`su`) apart. The
event says which level it was. Any number of hooks can be set, each with any number of levels:

| `SuEdge` | Called when usage |
| --- | --- |
| `Rising` | rises to `su` or more |
| `Falling` | falls below `su` |
| `Growth { within }` | grows by `su` or more within that time |

A heap with a warning level and a limit, whose garbage does not count against it:

```rust
use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use paragc::{Heap, SuEdge, SuMeasure, SuTrigger, Trace};

#[derive(Trace)]
struct Page([u64; 128]);

/// The host's number for this hook
const USAGE: u32 = 1;
/// What the program may take: 64 units, 8 MiB
const PAID: usize = 64;
/// Warn at 48 units, act on the first one past the limit
const LEVELS: [NonZeroUsize; 2] = [NonZeroUsize::new(48).unwrap(), NonZeroUsize::new(PAID + 1).unwrap()];

Heap::new(NonZeroUsize::MIN, |mut heap| {
    let [low, over] = [(); 2].map(|()| Arc::new(AtomicBool::new(false)));
    let flags = [Arc::clone(&low), Arc::clone(&over)];
    // The hook runs inside an allocation: it only sets a flag, one for each level
    heap.watch_su(USAGE, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &LEVELS, move |event| {
        flags[event.level].store(true, Ordering::Relaxed);
    });

    heap.scope(|s| {
        for _ in 0..20_000 {
            let _ = s.alloc(Page([0; 128]));
            // The runtime's safe point: nothing is held here but roots
            if low.swap(false, Ordering::Relaxed) {
                // Running low: tell the buyer, or collect early
            }
            if over.swap(false, Ordering::Relaxed) {
                s.shrink();
                assert!(s.su_current().total <= PAID, "still over: stop the program, or sell it more units");
            }
        }
    });
});
```

- Hooks run inside an allocation or a collection: they **must not use the heap**. Set a flag and act at a safe point.
- Hooks stay set. `set_su_level(number, level, Some(su))` moves one level, `None` revokes it; both also work inside a scope. `unwatch_su(number)` takes a hook away
  with all its levels.
- Usage is looked at when a block is taken, a large object made, bytes charged and a sweep finished, never per object.
- Nothing is refused and nothing collected on its own: what a level means is the host's decision.

The book has [a chapter on it](https://paragc.app238.com/storage-units.html): what exactly counts, when each trigger is called again, and
how to move from `set_limit`, which storage units replace.

## 🧠 How it works

| Part | Design |
| --- | --- |
| Blocks | Aligned to 32 KiB, so masking an object address finds its block. The block header holds line marks (one `u32` epoch per line) and an object-start bitmap (one bit per 8 bytes). An allocation buffer collects the start bits of the objects it allocates in the same bitmap word and writes them with one atomic OR when it moves to another word, adopts a new block, or a `scope` returns (nobody else reads them before: the buffer owns its blocks between collections, and background release only clears bits of old objects). |
| Allocation | A buffer owns one block and bumps through runs of lines whose mark ≠ the current epoch; when a run is too small it moves to the next one, then takes a block with free lines, then an empty block, then a new one. Objects larger than a line that do not fit the current run go to an overflow cursor (Immix overflow allocation): it looks at up to 8 available blocks for a long enough run, else opens a new block, and the current run stays for small objects. Objects over half a block (16 KiB) are allocated on their own, from 64 KiB with their own mmap. |
| Where blocks come from | On Linux and macOS each heap maps 2 MiB segments itself and cuts them into 32 KiB-aligned blocks; returned blocks past a warm pool give their memory back (`MADV_DONTNEED` on Linux, `MADV_FREE_REUSABLE` on macOS) and their addresses are reused from a lock-free pool, and the segments are unmapped when the heap drops (not the system allocator: aligned allocation costs extra, and memory freed to glibc or macOS's malloc stays resident). Other platforms and Miri use the global allocator. |
| Object header | 24 bytes: trace function, drop function, mark epoch (atomic), size in granules (top bit = large). |
| Marking | Roots are spread over the workers. Whoever swaps in the epoch first owns the object: it marks the lines it spans and pushes it to its own deque (types without edges are not pushed). |
| Termination | A worker whose deque is empty and that cannot steal counts itself idle and keeps stealing; when every worker is idle, marking is done. |
| Thread pool | A thread starts at the first collection large enough to need it and lives as long as the heap. A collection is handed out by bumping one atomic word (generation + number of participants) and unparking only those workers; idle workers back off, then park. A panic on a worker is re-raised on the collecting thread. |
| Sweeping | Workers claim blocks in batches, walk the start bitmap, drop unmarked objects and classify each block as empty / recyclable / full. Empty blocks beyond what the last round used go back to the system. `Heap::shrink` (call it when idle) runs a full collection, keeps no empty blocks, and madvises away whole pages of free lines in recyclable blocks. |
| Young evacuation | Every block allocated into since the last collection is marked for evacuation. `SkipRemembered` first marks the targets of remembered slots and of entries in place (objects already marked this round never move); every other young object reached is copied into available or new blocks, leaving a forwarding address, and the root table and the edges of scanned young objects are rewritten (`Trace::relocate`). `Full` has worker 0 rewrite the remembered slots too. Reference counts are settled after marking, with the moved addresses. Young collections never scan old objects, so a structure that indexes objects by address must itself be young while it points at young objects (move it into a fresh object when it changes). |
| Roots | Each `ScopeGlobal<'heap, 'heap, B>` owns a slot in an append-only table; freed slot numbers are folded into a read-only array at collection time and claimed with an atomic cursor during `scope`. |
| Weak references | Each `Weak<B>` owns a slot in the weak table (the same slot table, not a root set). In every pause, once marking (and evacuation) is done and before sweeping, the table is walked: a moved target gets its new address, an unmarked one is cleared (by CAS, so a handle dropped at the same time is not revived); during `scope` the table only points at live objects. Live targets get a stuck reference count: release by count runs in the background, concurrently with mutators, too late to clear weak references first, so only tracing may free them. Sticking happens in the same pause that computes the decrements, before the background processes them; an old object left with only weak references is cleared by the next full collection. During concurrent marking `upgrade` is a read barrier (the write barrier's `remember`: mark it, push it grey); otherwise an object only weakly reachable at the snapshot, taken out and stored under a black object during marking, would be missed. |
| References between heaps | Creating a `Far` (inside both heaps' `scope`) claims a slot in the target heap's root table that also records the holder heap; finalizing the object that holds the `Far` (sweeping or a reference-count release) returns the slot. Collecting the target heap alone treats these entries as roots, so young collections, reference counting and concurrent marking need nothing new. Entries are pinned: before an evacuating collection marks anything, the blocks holding entry targets drop out of evacuation (and become copy targets), so a `Far` never needs rewriting. `collect_group` does not take entries held inside the group as roots: each heap marks from its own roots, a traced `Far` hands its target to the target heap (seeded with that heap's epoch), and the heaps take turns until no heap has grey objects left; entries held inside the group whose target stayed unmarked belong to dead holders and are cleared, so a later collection never seeds a freed object. |
| Stale buffers | A buffer remembers (heap, collection count); after a collection it starts over, because its block was re-classified. |
| Concurrent marking | Start: finish the previous sweep (it judges by "mark ≠ that epoch", so it must end before the next marking stamps live objects with a newer one), raise a request bit in the gate word (top bit; low bits count threads inside `scope`), wait until no mutator is inside, mark the roots grey, drop the request. paragc does not scan stacks, so the snapshot has to be taken when no mutator holds an unrooted `ScopeLocal`. Then mark on the pool. During marking, a `Slot` write marks the value it overwrites and puts it in the heap's grey queue (snapshot at the beginning), new objects get the marking epoch and their lines marked (black). A line is free when its mark is older than the last finished epoch, so lines the marker has just stamped are never handed out. `finish_marking` drains the grey queue in parallel. |
| Concurrent sweeping | `finish_marking` hands every block and large object to the sweeper and returns. Claiming is an atomic cursor, so each block is swept exactly once by whoever claims it, before it is handed out: a mutator that needs a block first takes a swept one, otherwise claims an unswept block and sweeps it on the spot; `sweep_concurrently` sweeps the rest on the pool and waits for blocks others are still sweeping. New objects carry the last finished epoch, so allocations during sweeping are never taken for dead. `collect` = `finish_marking` + `sweep_concurrently`. |
| Evacuation | Only in a stop-the-world `finish_marking` (no concurrent marking in progress). Candidates: blocks that have not been allocated into since they were swept and hold less than a quarter of a block of live data; at least 4, at most 1024. The other swept blocks become copy targets. While marking, the first worker to reach an object in a candidate block claims it (mark word: copying), copies it into its own copy buffer (the new copy is marked, with start bit and line marks) and leaves a forwarding address in the old header; others wait or take the new address. Every edge is rewritten through `Trace::relocate`; root slots with a CAS, so a handle dropped on another thread meanwhile stays dropped. Sweeping clears the old copies' start bits without running their destructors. |
| Young collections | Sticky mark bits: objects marked with the last finished epoch are old, new objects start at 0 and are young. A young collection marks with that same epoch, so an old object stops the trace and a reached young object is promoted. Old → young edges can only come from `Slot` writes, so outside concurrent marking the barrier logs a slot of an old object whenever the value written is young (slots of young objects are not logged, since a young collection reaches them through the object itself; once a collection has traced an object, its slots are marked old); during concurrent marking every new object is black and survives as old, so nothing is logged. Only blocks allocated into since their last sweep are swept; the log is cleared by every collection. |
| Reference counting | RC(x) = edges to x from old objects; edges from a young object are counted when it is promoted. The count lives in the header next to the size (6 bits, sticky when full, plus a parity bit: a stop-the-world full collection flips it and recounts every edge exactly while it marks). A `Slot` remembers the value it last counted; an old object's slot is logged on its first write in a round, and a young collection settles it (new value +1, last counted −1), adds 1 for each current root and takes 1 off the previous round's roots (deferred root counting). Decrements run after all increments; an old object reaching zero has its edges decremented, is finalized and its start bit cleared, and the lines of affected blocks are recomputed. Concurrent marking recounts too (see below). With a single marking worker nobody else touches the counts, so the recount uses plain loads and stores instead of locked atomic read-modify-writes. |
| Background release | `finish_young` (the pause) settles increments and pushes decrements onto a queue; `collect_young` = `finish_young` + `sweep_concurrently`. Workers pop a decrement; whoever brings a count to zero finalizes the object, clears its start bit, queues decrements for its edges and records the block as dirty. Objects at zero have no counted references, and every root and promoted young object was counted, so mutators cannot reach them. Dirty blocks get their lines recomputed from the old objects left at the start of the next pause; a block allocated into since its last sweep keeps that status and is left to the young sweep (it may hold unswept dead young objects). Every collection first finishes pending decrements, before a recount could flip the parity under them. `collect_if_needed` runs a full collection every 16 young ones while counts are trusted, every 4 otherwise. |
| Concurrent recount | The handshake flips the parity and drops the slots logged before it (their old values belong to the previous counts; live containers get rescanned). Markers count every edge they scan. A slot is logged on its first write in the round during marking too; a marker that recounts a slot rereads it afterwards and logs it itself if a mutator wrote it in between (a young object's slot is not counted yet, so the mutator would not have logged it). Objects allocated black are queued and their edges counted at the finish; logged slots are then settled (new value +1, value last counted −1, decrements only for objects marked this round, since the dead ones are about to be swept). Counts are trusted again as soon as the finish returns. |

Work-stealing deques and backoff come from [crossbeam](https://github.com/crossbeam-rs/crossbeam) (`crossbeam-deque`,
`crossbeam-utils`); the append-only segmented vector and the push-only list used for blocks and roots are paragc's own
(`src/sync.rs`).

## 📏 Rules

- Heap types implement `Trace` (use `#[derive(Trace)]`) and must be `Send + Sync`: objects are read from any thread
  and traced and dropped on collector threads. Mutable edges go in `Slot<'heap, 'scope, T>` (an atomic pointer); writing one
  takes the `Scope` (`slot.set(m, v)`), so the barrier can see concurrent marking.
- `ScopeLocal<'heap, 'scope, T>` is `#[repr(transparent)]` over `NonNull<T>`. `ScopeLocal::from_raw` turns a data pointer from `ScopeLocal::as_ptr`,
  taken in the same `scope`, back into a `ScopeLocal` (for example out of a NaN-boxed value). Raw addresses stored inside heap
  objects are invisible to the collector: the type's `Trace` must rebuild them with `from_raw`, report them through
  `Tracer::edge`, and in `relocate` pass them to `Tracer::relocate` and write the new address back.
- A `Slot` / `WordSlot` is two words (the value and the value last counted). A `WordSlot` word with a pointer tag must point at a live object of the same heap. A single object is at most `MAX_OBJECT` bytes (just under 4 GiB, header included); `try_alloc_tail` refuses larger requests with an error.
- Objects can move during a stop-the-world collection. A `ScopeLocal` is only valid inside one `scope`, so this is invisible,
  but `ScopeLocal::as_ptr` may differ from one `scope` to the next. Hand-written `Trace` impls with edges must also implement
  `relocate` (the derive does it).
- Never call `mark_concurrently` from inside a `scope` on the same heap: it would wait for itself to leave.
- A type with `ScopeLocal` fields must not implement `Drop`: destructors run in no particular order, so a `Drop` could see
  objects that were already dropped. The derive checks this; `#[trace(unsafe_drop)]` opts out.
- Only objects reachable from a `ScopeGlobal` (or from a `Far` in another heap) survive a collection.
- A `Weak` does not keep its object alive: a young object with only weak references is cleared by the next young collection, an old one by the next full collection. Reading takes a `Scope` of its heap (`m.upgrade(&weak)`).
- A `Far` is created with `Far::new(holder, target, gc)` while inside both heaps' `scope`, can only be stored in the
  holder heap's objects (its brand), and is read with the target heap's `Scope` (`far.get(mb)`). It never changes;
  to point elsewhere, keep it in an object behind a `Slot` and replace that object. Edges within one heap use `Slot`.
- Cycles that span heaps are reclaimed only by `Heap::collect_group`.
- A root released while a collection is running may keep its object alive until the next one.
- `std` only.

## ✅ Verification

| Test | What it covers |
| --- | --- |
| `gc_from_raw_round_trip` | `ScopeLocal` and `Option<ScopeLocal>` are one pointer wide; a `ScopeLocal` taken apart with `as_ptr` and rebuilt with `from_raw` is the same object |
| `rooted_list_survives` · `garbage_is_finalized` · `heap_drop_finalizes_everything` | Survival, exact finalization counts, dropping the heap drops everything |
| `threads_mutate_at_once` · `blocks_are_reused` · `large_objects` | Concurrent mutators, line reuse keeps the block count flat, large objects |
| `deep_binary_tree` | A 20-level complete binary tree (≈1M nodes): cut half, then all, exact counts |
| `deep_chain` | A 1M-node chain cut in the middle; depth never touches the call stack |
| `eight_threads_eight_heaps_crossed` | 8 threads × 8 heaps: roots held across heaps, checked and released on other threads, released while all heaps collect in parallel, cycles through large objects |
| `crossed_deep_trees` | 8 heaps, each with a deep chain and a 15-level tree whose leaves anchor into the next heap's chain; every cut matches the expected finalization count |
| `concurrent_marking_while_relinking` | Mutators keep unlinking nodes (leaving them only on their stacks) and relinking them elsewhere, allocating and discarding, while another thread marks concurrently; after every cycle the reachable count is exact, and finalization equals the discards |
| `concurrent_sweeping_while_relinking` | The same mutators across concurrent marking, the `finish_marking` pause and concurrent sweeping (they sweep blocks lazily while another thread runs `sweep_concurrently`); nothing still linked is ever finalized, counts stay exact |
| `evacuation_compacts_sparse_blocks` | Keep 1 object in 16: the next collection evacuates the sparse blocks; fewer blocks, values intact, addresses changed, finalization exact |
| `evacuation_with_shared_children` | Many parents share a few children (one `Slot` and one plain field each), so several workers race to claim the same child; both edges of every parent end up at the same new copy, nothing is finalized twice |
| `young_collection_frees_only_young_garbage` | Young objects hung off an old object's slot, off an old node and under another young node survive; a young collection finalizes exactly the discarded young objects (by tracing) and the discarded old ones (by reference count) |
| `young_evacuation_moves_survivors` | A young chain on an old holder's slot and one on a root (garbage in between): `Full` moves all of it and slot and root follow; `SkipRemembered` keeps the slot's direct target in place and moves the rest; `Off` moves nothing; values unchanged, and reference counting still frees everything afterwards |
| `medium_objects_overflow_without_wasting_holes` | Small and medium objects in turn while blocks only have one-line holes: the small ones fill the old holes and the new blocks are just enough for the medium ones |
| `shrink_keeps_objects_and_reuses_lines` | After `shrink` returns free lines to the system, live objects are intact and allocating into those lines again works |
| `units_round_up` · `fragmentation_is_in_the_total_and_not_in_the_effective_measure` · `large_objects_count_in_both_until_they_die` · `shared_scopes_count_what_every_thread_made` · `total_drops_when_blocks_go_back` | Storage units: rounding; the effective measure exact to the byte across allocation, young and full collections and evacuation while the total keeps the holes; large objects; several threads; blocks given back |
| `rising_is_told_once_per_crossing` · `rising_after_a_young_collection` · `rising_while_sweeping_lazily` · `a_large_object_rises_too` · `falling_is_told_once_per_crossing` · `a_collection_makes_usage_fall` · `growth_is_told_when_it_is_fast` · `slow_growth_and_one_big_step_after_a_pause` · `levels_move_and_hooks_are_replaced_and_turned_off` · `each_level_of_a_hook_is_told_apart` · `levels_fall_and_grow_apart_too` · `one_level_moves_and_the_others_stay` · `a_hook_taken_away_is_dropped_and_silent` · `threads_that_cross_together_make_one_call` · `hooks_own_what_they_captured` | Hooks on storage units: one call per crossing in each direction and none the other way; old objects still count after a young collection and during a lazy sweep; fast growth told, slow growth not; levels moved, hooks replaced and off; several levels on one hook, each apart; one call when threads cross together |
| `due_calls_the_hook_once` · `every_collection_arms_it_again` · `collecting_inside_the_scope_arms_it_again` · `collect_if_needed_follows_the_threshold` · `the_growth_policy_without_a_threshold` · `a_large_object_counts` · `a_request_calls_the_hook_once_per_round` · `no_hook_no_call` | The collection threshold: one hook call per round, armed again by full, young and in-scope collections; `collect_if_needed` collects at the same threshold and not below it; with no threshold the growth policy decides; large objects count; a request calls the hook once per round; nothing without a hook |
| `serial_drop_stays_on_the_caller` | With parallel drop off, objects freed by reference counting, young / full sweeps and heap drop are all destroyed on the caller thread, none missing |
| `promoted_slots_remember_young_values` | A holder promoted by a young collection before the first full one: a young leaf written into it afterwards survives the next young collection |
| `young_collections_while_relinking` | Mutators moving nodes between old and young objects, with young collections, concurrent marking finished by a young collection, and full collections in turn; counts exact every round |
| `background_release_while_mutating` | An old chain dropped at once: `finish_young` returns with nothing freed yet; the cascade then runs on the pool while mutators keep relinking, freeing nothing still linked; at the next pause the freed lines are reused |
| `concurrent_marking_recounts` | After one concurrent mark (mutators relinking, black objects hanging nodes under themselves) the counts are trusted at once: a dropped old chain is freed by count at the next young collection, and later rounds never free a linked node |
| `reference_counting_leaves_cycles_to_tracing` | Chains of old objects dropped at once are freed by their counts at a young collection (a 500-deep cascade); two-node rings stay until a full collection |
| `far_targets_are_pinned_during_young_evacuation` | Young evacuation (`Full`) does not move young objects another heap points at through `Far`; those held only by roots move |
| `far_targets_are_pinned_during_evacuation` | Sparse blocks, half of the survivors also held from another heap: the collection evacuates the other half, the held objects stay where they are (the root path and the `Far` see the same object), finalization exact |
| `weak_does_not_keep_alive` · `weak_inside_heap_objects` | Objects left with only weak references are collected and their weak references cleared, live ones read back their values; weak references stored in heap objects go with their holder |
| `weak_follows_evacuation` · `young_collection_clears_young_targets` | After evacuation weak and strong references see the same new copy and the old copy is not finalized; under all three young evacuation modes young objects with no strong reference are cleared and survivors read back their values |
| `weak_targets_wait_for_tracing` | An old object loses its last strong reference: without a weak reference it is released by count, with one it waits for a full collection |
| `upgrade_during_concurrent_marking_keeps_target` · `weak_churn_while_marking_concurrently` | An object only weakly reachable at the snapshot, taken out during marking and stored in another object, survives the finish (read barrier); 4 threads make weak references, take objects out and store them while another thread marks concurrently, with exact finalization counts every round |
| `survives_full_collections_and_cut_frees_the_rest` · `young_collection_*` · `concurrent_marking_while_rewriting` | `WordSlot`: tags and numbers unchanged through full, young (all three modes) and concurrent collections, the targets stay alive; replacing a pointer word with a number frees what it held, by count and by tracing |
| `group_collection_clears_weak` | An object reachable only through another heap's `Far`: not cleared by its own heap's collection, cleared by a group collection after the holder dies |
| `far_keeps_target_until_holder_dies` · `far_survives_holder_heap_drop_order` | A target with no root of its own survives full and young collections of its heap while the holder lives, and goes once the holder heap has finalized the holder; dropping the target heap first is safe |
| `cross_heap_cycle_needs_group_collection` · `rings_over_eight_heaps` | Rings across 2 and 8 heaps survive collecting each heap alone; a group missing some of the heaps keeps them (outside holders are roots); the full group frees exactly the unrooted rings, the kept rings stay walkable |
| `outlives_the_process_that_made_it` · `ends_only_when_unlinked` · `numbers_are_unique_in_a_directory_and_stale_ones_are_used_again` | `Segment`: its maker exits or is killed and what it stored is still there; a segment that can be opened is complete; only unlinking ends it, and existing mappings go on; 8 processes creating at once get distinct numbers; leftovers of a killed creator are cleared |
| `eight_threads_relink_far_holders` | 8 threads × 8 heaps keep replacing holders that point into other heaps and reading them back, while another thread marks every heap concurrently; full, young and group collections in turn; every target finalized at the end, none early |

All of them except those of `Segment` (Miri cannot map files) also run under Miri with both Stacked Borrows and Tree Borrows (scaled down under `cfg(miri)`).
`-Zmiri-ignore-leaks` is needed because crossbeam-epoch's global collector still holds deferred garbage at exit; at
4 collector threads per heap Stacked Borrows also reports a violation inside crossbeam-epoch itself, so the tests use 2
under Miri; the two concurrent `gc` tests and `far_targets_are_pinned_during_evacuation` /
`eight_threads_relink_far_holders` still hit that crossbeam-epoch violation under Stacked Borrows (inside a
crossbeam-deque push), and are clean under Tree Borrows:

```sh
cargo test --test gc -- --exact <name>          # also --test far · --test weak · --test word · --test segment
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks" cargo +nightly miri test --test gc -- --exact <name>
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks -Zmiri-tree-borrows" cargo +nightly miri test --test gc -- --exact <name>
```

## 📊 Benchmarks

Against cppgc (V8's Oilpan), gc-arena, gc (rust-gc) and dumpster on a 16-core machine; wall ms, best of 5. Setup,
workloads, every configuration and how to read them: **[benches/benchmark.md](benches/benchmark.md)**.

| | paragc | cppgc | gc-arena | dumpster | gc |
| --- | ---: | ---: | ---: | ---: | ---: |
| Pause, 1M live + 1M dead, 1 thread | 20.2 | 44.2 | **16.3** | **16.3** | 90.2 |
| Pause, 16 threads | **4.2** | 44.9 | – | – | – |
| Pause, concurrent marking + sweeping, 1 thread | **0.02** | – | – | – | – |
| GCBench, 1 thread | **50.3** | 121.0 | 118.0 | 97.8 | 294.6 |
| GCBench, 4 threads | **54.3** | 94.2 | – | – | – |
| Many mutators, 16 threads | **9.0** | – | – | 343.5 | – |
| Fragmentation (~80 MB live), RSS after / peak MB | **111 / 416** | 445 / 1894 | – | – | – |

Serially gc-arena and dumpster pause shorter (paragc's full collection also rebuilds reference counts); with threads,
and in throughput, paragc leads. cppgc's forced full
collection marks on one thread even with every parallel flag on, and pays an FFI call per allocation and edge here.

## 🗺️ Roadmap

Done: parallel stop-the-world collection, a persistent pool, concurrent marking, concurrent and lazy sweeping,
opportunistic evacuation, young collections, reference counting for old objects with decrements processed concurrently,
full tracing run only every 16 young collections, concurrent marking that recounts, a cheaper single-threaded
recount, and direct references between heaps of one process with group collection for cycles across them. Next: the heap itself
lives in a `Segment`, so that its file is the heap, to be kept, copied and opened by any process
([design](docs/heap-image.zh-CN.md)). Other possible steps: a concurrent young collection, and a smaller `Slot` (it is two words to remember the
value last counted).

## 📜 License

MIT © Jabberwocky238

<div align="right"><a href="#top">⬆ back to top</a></div>
