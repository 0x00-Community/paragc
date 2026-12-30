# Limits and open problems

## The private heap

- **No stack scanning.** Every object that must survive a collection is reachable from a `ScopeGlobal`.
- **Just under 4 GiB per object.** The header stores the size in 24 bits, counting lines for a large object.
- **`Slot` is two words**: the value and the value last counted for reference counting.
- **Concurrent young collections do not exist.** A young collection is a pause, short as it is.
- **Address-indexed structures** must stay young while they point at young objects (see [Young collections](young.md)).
- **Storage units leave out** the collector's own tables, and a level is a whole unit of 128 KiB
  (see [Storage units](storage-units.md)).

## Heaps in files

- **One process at a time** writes to a heap in a file. Several at once is a design, not code.
- **Trust.** A file is taken at its word: a checksum of the tables finds accidents, not ill will, which is why `Heap::open` is unsafe.
- **The same program.** The keys of types include the version of the compiler and the definition of the type, so a file
  from before a change to either is refused. Nothing converts old files.
- **A copy is a heap of its own.** After `Heap::dump` the heap and the one opened from the file have the same number, but not the
  same objects from then on: a `Fat` made in one of them means nothing in the other.

See [Heaps in files](files.md).

## The object model above paragc (j8)

A heap can be written to a file only if every object in it is [self-contained](files.md#what-can-be-in-a-file). In j8 today:

| Part of a JS object | Where it lives | Self-contained |
| --- | --- | --- |
| strings | GC heap, bytes in the object's tail | ✓ |
| shapes (property names, attributes, transitions) | GC heap, referenced through [handles](handles.md) (j8 #55) | ✗ (its tables are malloc'd, and freed by a destructor) |
| property values (inline slots, the store) | GC heap | ✓ |
| dictionary-mode properties | GC objects holding `Vec` and `HashMap` | ✗ |
| functions | bytecode and inline caches in one GC object per function (j8 #55) | ✗ |
| host objects | `Box<dyn Any>` | ✗ |

**Shapes were the hard part.** Shape identity is compared everywhere: inline caches compare it, and the JIT bakes it
into machine code (`CheckShape`). A shape that is an ordinary moving GC object would break both if identity were its
address. The candidates were:

1. ~~**Immortal shapes in a fixed place.**~~ **Rejected**: it breaks [core principle 1](principles.md), nothing is immortal.
2. **Shapes as moving GC objects.** Memory is reclaimed, but caches need traced references and the JIT needs an identity
   that survives moves.
3. **Shapes in a space that does not move**, still collected. This needs pinned allocation.

j8 took option 2, made workable by [handles](handles.md): a shape is allocated with `alloc_handle` and its identity is
the handle id, which does not change when the shape moves. Caches and generated code compare ids, and the compiled
functions that hold them are GC objects too, so shapes and code die once nothing reaches them.

In detail:

1. **Identity is the handle id.** Inline caches compare shape identities, and the JIT bakes them into machine code
   (`CheckShape`). A shape is allocated with [`alloc_handle`](handles.md), and the object's shape word holds its handle
   id. When paragc moves the shape it rewrites only the handle entry, so the id, the caches and the machine code stay
   valid. The JIT never dereferences the word; it only compares it.
2. **Who keeps a shape alive.** Objects (through `Props.shape`), prototypes (`shape_root`), and the inline caches,
   literal caches and JIT code of a function, all held in that function's `Loaded` object. Transitions from a shape to
   its children are weak: a child nobody uses is collected, and adding the same property later makes a new one.
3. **Growth.** Transitions sit in a `Vec` that drops cleared entries whenever a child is added; the hash index is built
   lazily; property names are shared with the parent through an `Arc<Prefix>`. All of this is malloc'd memory that the
   shape's destructor frees when the shape dies.
4. **Compiled code is collected too.** Each function's `Loaded` is a handle object; closures, module records and
   paused frames hold it as a traced `Code`, and the functions of one module hang from one `Unit`. The executor's table
   from function ids to code holds only weak references.
