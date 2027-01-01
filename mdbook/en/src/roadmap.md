# Roadmap

## Done

| Version | What |
| --- | --- |
| up to 0.4 | parallel stop-the-world collection and a persistent pool; concurrent marking; concurrent and lazy sweeping; opportunistic evacuation; young collections; reference counting with background release; tracing every 16 young collections; concurrent recount; `Far` and group collections |
| 0.5 | cross-heaps on shared memory with several processes and crash recovery; `CrossHeapRef` and group collections across cross-heaps; heap numbers and restarts; heap lifetime tied to the owner; `WordSlot` and `Weak` |
| 0.6.0 | the `crossheap` feature (Linux only); the `Public*` API renamed to `CrossHeap*`; `CrossHeapWeak`, birth stamps and signatures; `open_fd`; the mailbox; shrinking cross-heaps; promotion into an attached cross-heap with owner-only collection; deferred promotion of private objects written into cross-heap slots; `sign_promoted` |
| 0.6.1 | `alloc_tail` / `alloc_shared_tail` |
| 0.6.2 | `Handle` / `HandleSlot` / `alloc_handle`: references through a handle table |
| 0.6.3 | `Handle::from_id` |
| 0.7.0 | scopes: `Heap<'heap>` / `Scope<'heap, 'life>` nesting and collecting in place, `ScopeLocal` (was `Gc`), `ScopeGlobal` (was `Root`), `Slot` (was `GcSlot`), `'heap` / `'xheap` brands |
| 0.7.1 | allocation limit: `Heap::used` (bytes the heap holds), `Heap::set_limit` / `Heap::on_limit` and `Scope::set_limit` / `Scope::used`, a hook once the heap holds more than a limit |
| 0.7.2 | collection threshold: `Heap::set_collect_threshold`, `Heap::on_collect_needed` (called once per round when a collection is due, armed again by every collection), `Heap::request_collect` / `Scope::request_collect` for a manual trigger; `collect_if_needed` uses the same threshold |
| 0.7.3 | cross-heap for j8's plain objects: `Shared::shareable` (per-object promotion) with pinned slots for edges to private objects that stay behind; `Scope::alloc_shared_handle` (handle entries in the cross-heap, `Handle` / `HandleSlot` are `Shared`); `alloc_handle_tail` / `alloc_shared_handle_tail`; `Heap::attach_cross_heap` takes over a persisted cross-heap whose owner is gone |
| 0.8.0 | storage units in place of the byte limit (an API break): `Heap::su_current`, `Heap::effective`, `Heap::watch_su` / `Heap::set_su_level` / `Heap::unwatch_su`; `Heap::set_limit`, `Heap::on_limit` and `Scope::set_limit` are gone ([how to move](storage-units.md#coming-from-set_limit)) |
| 0.9.0 | a heap is one `Segment`, which can be a file: `Heap::dump`, `Heap::save`, `Heap::open`; numbers for types in object headers, which are 16 bytes now; `Fat`, a pointer from outside the heap. Gone: cross-heaps and everything of the `crossheap` feature, `Far` and group collections, notification of cleared weak references |
| 0.9.1 | Windows: a heap is one stretch of memory there too, taken and given back as needed; heaps in files are still for Linux and macOS |
| 0.9.2 | functable is no longer a dependency; a hook on storage units that is taken away and set again under its number is called after the others, no longer at its former place |
| 0.9.3 | The collector needs `core` and `alloc` only; threads, heaps in files, snapshots and `SuEdge::Growth` are behind the feature `std`, on by default. `Heap::numbered` makes a heap with a number of the caller's |

## Next

- **j8's heap in a file**: its objects have to be self-contained first ([what is missing](limits.md#the-object-model-above-paragc-j8)).
- **Several processes at work in one heap at the same time.** Now they take turns ([Heaps in files](files.md)).
- **A concurrent young collection**, and a one-word `Slot`.
