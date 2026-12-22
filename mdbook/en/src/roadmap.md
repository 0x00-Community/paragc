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

## Next

- **Cross-process JS objects in j8**, stage by stage:
  1. an isolate takes a cross-heap and signs shared objects when a turn ends (done);
  2. strings in the GC heap (done);
  3. shapes and compiled functions in the GC heap, referenced through handles;
  4. ordinary objects and arrays;
  5. functions, with bytecode in the cross-heap;
  6. host objects, through the owner and the mailbox.
- **Cross-heaps with concurrent marking, young collections and reference counting**, so a large shared old generation
  does not mean long pauses.
- **Concurrent marking with a cross-heap attached.**
- **A concurrent young collection**, and a one-word `Slot`.
