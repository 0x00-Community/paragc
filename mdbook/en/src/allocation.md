# Allocation

## The thread-local buffer

Each thread in a `scope` allocates through a `Tlab`: a cursor and a limit inside one block. An allocation that fits
bumps the cursor and writes the header; nothing else is shared.

When the current run of free lines is too small, the buffer tries, in order:

1. the next run of free lines in the same block (a line is free when its mark is older than the last finished epoch);
2. a recyclable block, one that the last sweep found with free lines;
3. an empty block;
4. a new block from the segment pool.

Taking a block is one atomic operation on a lock-free list.

## Overflow allocation

Objects larger than a line that do not fit the current run go to a second cursor, the **overflow cursor** (Immix
overflow allocation). It looks at up to `OVERFLOW_TRIES` (8) available blocks for a run long enough, otherwise it opens
a fresh block. The current run stays in place for small objects, so a medium object never throws away a good hole.

## Large objects

An object above `LARGE` (16 KiB) is allocated on its own:

- up to 64 KiB, from runs of blocks;
- from 64 KiB, with its own `mmap`.

Large objects are never moved. Sweeping frees them whole. Their size is rounded up to whole lines (256 bytes), which
the header counts, so one object can be just under 4 GiB (`MAX_OBJECT`).

## Black allocation

During concurrent marking, a new object gets the current marking epoch, and its lines are marked as well. It is
allocated "black", so the marker never has to scan it. Its address goes to a list, so that its edges are counted at the
end of marking.

## Allocating with a tail

`Scope::alloc_tail(value, tail, fill)` allocates an object followed by `tail` bytes of plain data:

- the tail starts right after `T` (at `size_of::<T>()` from the data pointer), and `fill` writes all of it before the
  object can be reached;
- the collector never looks inside the tail, but copies it with the object when the object moves or is promoted,
  because the header size covers it;
- the type keeps the tail's length itself.

j8 stores the bytes of every JS string this way. `alloc_shared_tail` is the same for shareable objects (see
[Promotion](promotion.md)).

The tail's length comes from the program, so it can be larger than one object may be (`MAX_OBJECT`, header and value
included). `Scope::try_alloc_tail` (and `try_alloc_handle_tail`, `try_alloc_shared_tail`, `try_alloc_shared_handle_tail`)
refuse such a request with `AllocError::TooLarge`, and a large object the system has no memory for with
`AllocError::OutOfMemory`. Nothing is taken, registered or counted then. The plain `alloc_tail` panics on a request
that is too large, also before taking anything. A large object is handed to sweeping only once its header and value
are written, because sweeping frees it with the size its header holds.

## Buffers across collections

A buffer remembers the heap and the collection count it belongs to. After a collection it starts over, because the
sweep may have reclassified its block.

## The allocation limit

`Heap::set_limit(Some(bytes))` arms a limit on the bytes the heap holds (`Heap::used`): its blocks (counted where a block
is taken from and given back to the heap's pages, so blocks the collector opens while evacuating count too) plus its large
objects. The count does not depend on which collection ran last, and it drops only when sweeping gives blocks back or
frees large objects. Empty blocks a collection keeps as spares for the next round still count as held until they
are given back (`Heap::shrink` keeps none). Taking a block for allocation (a swept one or a fresh one) or making a large object checks it; the
first one past the limit calls the hook set with `Heap::on_limit`, once, on the allocating thread, and the limit disarms
itself. Arming it again (`Scope::set_limit` works while mutators run) waits for the next block taken past it. Allocation
inside a block never looks at the limit, and with no limit armed the check is one atomic load per block.

The hook runs inside an allocation, so it must not touch the heap: it sets a flag that the runtime above acts on at a
safe point or at its next check. j8 uses it for a heap limit: the hook interrupts the running JS, which asks the
embedder's callback for a new limit and stops the JS when the callback does not raise it. Memory that objects own outside
the heap counts only when it is charged (see below). Allocation in a cross-heap is not counted.

## Bytes outside the heap

An object can own memory the heap never sees, such as a `Vec` or an `ArrayBuffer`'s bytes. Without telling the heap,
a program that makes and drops big buffers and little else never makes a collection due, and the buffers are freed
late. `Scope::charge_external(bytes)` (or `Heap::charge_external`) tells it. The bytes then count like a large object
made now:

- in `Heap::used`, so against the limit (the limit hook can fire on the charge);
- towards the collection threshold;
- in the growth policy, once they survive a collection.

The returned `ExternalCharge` gives the bytes back when dropped. Keep it with the memory, inside the object, so that
finalizing the object gives the bytes back with it. A charge refers only to the heap's counter, so it may be dropped on
a collector thread or after the heap is gone. For memory that grows or shrinks, `ExternalCharge::merge` takes a new
charge of the same heap into it and `ExternalCharge::release` gives part of it back. `Heap::is_charged` tells whether a charge counts against this heap, for
memory that moves between heaps.

A runtime that must refuse an allocation over its limit (a JavaScript `RangeError`) cannot always collect on the spot.
`Heap::taken_since_collection` (also on `Scope`) is what the collection threshold is compared with: the bytes taken in
blocks and large objects plus the bytes charged since the last collection. It bounds the garbage among newly made
objects, so the runtime can tell whether the collection it is waiting for may bring `used` back under the limit.

## The collection threshold

`Heap::set_collect_threshold(Some(bytes))` says when a collection is due: once `bytes` were newly taken since the last
collection (blocks taken for allocation and large objects made, the same count as `Stats::allocated`, plus bytes
charged outside the heap). `None`, the default, keeps the growth policy of `collect_if_needed`: live bytes after the
last collection plus the charged bytes that survived it, times `GROWTH`, at least `MIN_TRIGGER`. `collect_if_needed` collects at exactly this threshold, so the hook and the policy never disagree.

The first block taken or large object made past it calls the hook set with `Heap::on_collect_needed`, once, on the
allocating thread; `Heap::request_collect()` (also `Scope::request_collect`) calls the same hook from any thread, for a
host's memory-pressure signal or a test's `gc()`. The hook is not called again until a collection runs, and every
collection (full, young, inside a scope or not) arms it again. Unlike the allocation limit, which disarms for good,
this one keeps watching.

paragc has no safepoints of its own (stop-the-world is a `&mut` borrow), so the hook must not touch the heap: it tells the
runtime, which collects at its next safe point, where everything it holds is reachable from roots. j8 interrupts the
running JS and collects at the interrupt check, with its interpreter frames as roots.
