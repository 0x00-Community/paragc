# Glossary

| Term | Meaning |
| --- | --- |
| block | 32 KiB aligned unit of heap memory |
| line | 256 B unit of reuse inside a block |
| granule | 8 B, the allocation alignment |
| epoch | the number a collection writes into mark words and line marks; never cleared |
| scope | `Heap::scope`, a call during which the thread may allocate and use `ScopeLocal` handles |
| brand | `'heap` (or `'xheap`), the lifetime that ties everything of one heap together; also the `brand!` type mapping `'heap` and `'scope` back onto a stored type |
| scope | a stretch of work on a heap; scopes nest, and an exclusive one may collect ([Scopes and lifetimes](scopes.md)) |
| root | `ScopeGlobal<'heap, 'heap, B>`, a handle with no lifetime that keeps its object alive |
| handle | `Handle<'heap, 'scope, T>`, a reference to an entry of the handle table; moving the object rewrites the entry, never the handle |
| tlab | thread-local allocation buffer |
| overflow cursor | second allocation cursor for medium objects that do not fit the current run |
| black allocation | giving new objects the marking epoch during concurrent marking |
| SATB | snapshot at the beginning: the write barrier marks overwritten values during concurrent marking |
| evacuation | copying live objects out of sparse blocks while marking |
| forwarding address | the new address left in an old header after a move |
| young / old | not yet / already marked with the last finished epoch (sticky mark bits) |
| remembered set | slots of old objects that were written with young values |
| RC | reference count of edges from old objects |
| parity | the bit that tells current counts from the previous generation's |
| `Fat` | a pointer to an object from outside its heap: the number of the heap and that of an entry; keeps nothing alive |
| segment | the memory of one heap, which can be a file |
| fixed region | the region at 64 TiB, the same address in every process |
| type key | hash of a shareable type's name, size and pointer map |
| pointer map | offsets of the pointer fields of a shareable type |
