# 堆快照

`Heap::snapshot()`（`Scope` 上也有）先收集一次，再列出还活着的对象，用来查内存去了哪里、为什么不释放。

```rust
let snapshot = heap.snapshot();
for (i, object) in snapshot.objects().iter().enumerate().filter(|(_, o)| o.bytes > 1 << 20) {
    let path: Vec<_> = snapshot.path_to(i).iter().map(|&at| snapshot.objects()[at].type_name).collect();
    println!("{} 字节，被 {path:?} 留住", object.bytes);
}
```

| | |
| --- | --- |
| `objects()` | 每个活对象一次：Rust 类型名、连头在内的字节数、当时的地址 |
| `roots()` | 从堆外留住的对象：`ScopeGlobal`，或别的堆里的 `Far` |
| `holds(i)` | 对象 `i` 引用的对象，每条引用一次 |
| `path_to(i)` | 从根到对象 `i` 的一条最短链 |

- 各对象的大小加起来等于 `Heap::effective()` 减去堆外计入的字节。
- 弱引用和 `Ephemerons` 的键不留住对象，所以不列；条目的值会列。
- 别的堆和跨堆里的对象不列。
- 取快照要独占堆（`&mut`），和每次完整收集一样。单线程遍历；清单里每个对象 72 字节，每条引用 8 字节。
- 对象会搬动，地址只在同一份快照里有意义。两份快照要按类型的数量来比。

做法是给 `Tracer` 加第三种模式：照标记时那样调 `Trace::trace`，但只记下每条边，不跟着走，所以标记、计数和槽都不变。
