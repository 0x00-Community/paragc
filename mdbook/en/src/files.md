# Heaps in files, and pointers between heaps

A heap is one stretch of memory, a `Segment`. It can be memory of the process, or a file (Linux and macOS). The file is the
memory as it is: nothing is translated when it is written or read.

| | Memory | What is written to the heap |
| --- | --- | --- |
| `Heap::new` · `Segment::anonymous(id)` | of the process | ends with the process |
| `Segment::create(path, id)` · `Segment::open(path)` | the file itself | is in the file |
| `Segment::load(path)` | the file, copied where it is written to | stays with the process; the file does not change |

## Writing and opening

```rust
heap.dump(path, &root)?;                       // a copy in a new file; the heap goes on
heap.save(&root)?;                             // ends a heap that was made in a file, and leaves it there
let (heap, root) = unsafe { Heap::open::<RootB>(threads, Segment::load(path)?, types) }?;
```

- One object is the root, and it is what is found again. Whatever else is alive is written as well and dies at the first full
  collection after opening.
- Any number of processes can `load` one file at the same time. Only one can have it `open`: a file lock keeps the others out,
  and they get `WouldBlock`. Processes take turns with a heap; they do not work in it together.
- A file is complete only after `dump` or `save`. One whose process ended before that is refused.
- `open` is unsafe because the addresses in the file are used as they are. A checksum of the tables finds accidents, not ill will.

## What can be in a file

Objects that are self-contained: numbers, slots, handles, arrays and options of these, and bytes behind the object
(`alloc_tail`). `#[derive(Trace)]` works it out (`Trace::SELF_CONTAINED`). An object with a `Box`, a `String` or an `Arc` works in
the heap as ever, but `dump` refuses a heap in which one is alive, and names its type.

Headers hold a type number. The file has the numbers in use with a key for each type, made from its name, size, alignment,
definition and the version of the compiler. A type that has changed since, or that the program does not name, is refused. Types that edges lead
to are found from the root's; those behind a `WordSlot` are given in a `TypeSet`.

## Addresses

Edges are addresses. The file says where the memory was, and it is mapped there again if those addresses are free; opening then takes time by
the number of blocks. Otherwise every edge is rewritten once, which takes time by the number of objects.

## Thin and fat pointers

- **Thin** (`ScopeLocal`, `Slot`): the address, inside one heap.
- **Fat** (`Fat<B>`, 12 bytes): the heap's `u32` number and the object's entry in that heap's table of handles, for use anywhere else: in objects of
  other heaps, in other processes, in files.

```rust
let fat = a.scope(|s| s.fat::<NodeB>(node));   // in the heap of the object
a.scope(|s| s.thin(fat))                       // Some(node), or None: another heap, or the object is dead
```

A fat pointer stays right when the object moves or its heap is mapped elsewhere. The entry of a dead object is used again,
but the pointer also says which use of it is meant, so it never finds another object. It is three numbers and **keeps nothing
alive**: the heap of the object has to have its own reason to keep it. Whoever makes the segments gives heaps that know of
each other different numbers.
