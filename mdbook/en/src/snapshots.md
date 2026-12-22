# Snapshots

`Heap::snapshot()` (also on `Scope`) collects and then lists what is alive, for finding out where memory went and why it stays.

```rust
let snapshot = heap.snapshot();
for (i, object) in snapshot.objects().iter().enumerate().filter(|(_, o)| o.bytes > 1 << 20) {
    let path: Vec<_> = snapshot.path_to(i).iter().map(|&at| snapshot.objects()[at].type_name).collect();
    println!("{} bytes held by {path:?}", object.bytes);
}
```

| | |
| --- | --- |
| `objects()` | every live object once: its Rust type's name, its bytes with the header, and where it was |
| `roots()` | the objects held from outside: by a `ScopeGlobal`, or by a `Far` in another heap |
| `holds(i)` | the objects that object `i` holds, once for each reference |
| `path_to(i)` | a shortest chain from a root to object `i` |

- The sizes add up to `Heap::effective()` without the bytes charged outside the heap.
- Weak references and the keys of `Ephemerons` hold nothing, so they do not show; an entry's value does.
- Objects in other heaps and in a cross-heap are left out.
- Taking it needs the heap alone (`&mut`), as every full collection does. One thread walks the heap. The
  list takes 72 bytes for each object and 8 for each reference.
- An address tells objects apart within one snapshot only, as objects move. To compare two, count by type.

It works by a third mode of `Tracer`: `Trace::trace` is called as in marking, but each edge is noted instead of followed, so no mark, count or slot
changes.
