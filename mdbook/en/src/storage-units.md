# Storage units

A host that runs other people's programs sells them memory. paragc counts what a heap takes in **storage units** (SU) of
128 KiB (`paragc::BYTES_PER_SU`), and calls the host when that changes in a way it watches. Counting, triggers and the
table of hooks are one module, `src/storageunit.rs`.

## Two measures

`Heap::su_current()` (also on `Scope`) returns a `SuUsage`, worked out at each call and stored nowhere. Both numbers are
rounded up, so a unit begun counts.

| Field | What it is | In bytes |
| --- | --- | --- |
| `total` | what the heap holds, free space and fragmentation included | `Heap::used()` |
| `effective` | what its objects take of that | `Heap::effective()` |

What goes into each:

| | `total` | `effective` |
| --- | --- | --- |
| Live objects, headers included | yes | yes |
| Garbage not collected yet | yes | yes |
| Large objects | yes | yes |
| Bytes charged with `charge_external` or `charge_held` | yes | yes |
| Holes between objects, the rest of a block being filled | yes | no |
| Empty blocks kept as spares for the next round | yes | no |
| Objects in a cross-heap | no | no |
| The collector's own tables (roots, handles, queues) | no | no |

`effective` is exact to the byte: an object is counted when it is allocated and taken off when it is swept, released by
its reference count or promoted into a cross-heap. Moving an object changes nothing. To keep allocation free of shared
counters, a `Tlab` reports the bytes it cut when it takes a block and when its scope ends. `Scope::su_current` reports its
own buffer first; what scopes open on *other* threads cut from their current blocks may be missing, at most two blocks each.

Which one to use:

- **Bill by `total`.** It is the memory the machine is without.
- **Limit by `effective`, after a collection.** A hook on it tells that usage passed the limit, garbage included; collect at the next safe point, and stop
  the program only if `effective` is still over. `total` would stop programs whose data fits: right after a long stretch without a collection it still
  holds blocks that a few live objects are strewn over, and only blocks an earlier collection swept are compacted, so it follows after the next one.
- **Compare them** to see fragmentation. After `collect` a wide gap may also be spare blocks: `shrink` gives those back.

## Hooks

`Heap::watch_su(watch, trigger, &levels, hook)` puts a hook in the heap's function table (a
[functable](https://crates.io/crates/functable) `FnTable`) under `watch`, a number the host picks. Any number of hooks can be
set; setting one under a number in use replaces it. A trigger names the measure and the change to wait for, and `levels` says at how many units, one or several:

```rust
// 50 %, 80 % and 100 % of 100 units
heap.watch_su(1, SuTrigger { measure: SuMeasure::Total, edge: SuEdge::Rising }, &[50, 80, 100].map(units), hook);
```

(`units` stands for `|su| NonZeroUsize::new(su).unwrap()`.) Every level waits for its change apart from the others:

| `SuEdge` | Called when usage | Called again |
| --- | --- | --- |
| `Rising` | goes from below `su` to `su` or more | once it was below `su` and comes back |
| `Falling` | goes from `su` or more to below `su` | once it was at `su` and falls again |
| `Growth { within }` | grew by `su` or more within that time | once it grew by `su` more, measured from the last call |

- **Rising** counts usage that is already at `su` when the hook is set, and calls at the next look.
- **Falling** needs usage to have been at `su` first. For a pair with some distance between them, set a `Rising` hook
  and a `Falling` one with lower levels, under two numbers.
- **Growth** is measured from the lowest usage in the time given, in steps of an eighth of it: growth within 7/8 of the time
  is always seen, growth over more than the whole time never is. Times below 8 ms count as 8 ms. One big allocation after a
  pause counts from the usage before the pause.

The hook gets a `SuEvent`: its number (`watch`), which of its levels it was (`level`, counted from 0 in the order given), that
level in units (`su`) and the usage that set it off. When usage passes several levels at once, the hook is called for each, in
the order they were given; each call has the same usage. When several threads cross a level together, one of
them makes the call.

Hooks stay set until they are taken away or the heap is dropped:

| To | Call | Works in a scope |
| --- | --- | --- |
| move a level | `set_su_level(watch, level, Some(su))` | yes |
| revoke a level | `set_su_level(watch, level, None)` | yes |
| take the hook away, with all its levels | `Heap::unwatch_su(watch)` | no: it drops the closure, so it takes `&mut Heap` |

`set_su_level(watch, level, Some(su))` moves one level, which waits for its change
anew; a revoked level is silent until a later `Some` sets it again. The other levels are left alone. Both also work on
`Scope`, while the program runs. The result is `false` when there is no such hook or level. How many levels a hook has is fixed
when it is set: set it again for more, or give it spare ones and turn them off.

## When usage is looked at

| Moment | Thread |
| --- | --- |
| A `Tlab` took a block | the allocating thread |
| A large object was made | the allocating thread |
| Bytes were charged with `charge_external` or `charge_held` | the charging thread |
| A sweep finished: at the end of `collect`, `collect_young`, `collect_group`, `shrink` and `sweep_concurrently` | the thread that called it |

Three things follow:

- A hook can be late by what fits in a block, and a large object or a charge is already made when the hook hears of it.
- Dropping an `ExternalCharge` calls nobody: a `Falling` hook hears of it at the next of these moments.
- `finish_marking` and `finish_young` only hand blocks to the sweeper. Usage falls as the sweep goes on, and is looked at when
  a mutator next takes a block or `sweep_concurrently` returns.

Allocation inside a block never looks. With no hooks set, a look is one length test; with hooks, a few atomic loads and, for
`Growth`, reading the clock.

## What a hook may do

A hook runs **inside an allocation or a collection**. It must not use the heap, and it should not block: set a flag, or wake
the thread that decides. The runtime acts at its next safe point, where everything it holds hangs from roots. The closure must
be `Send + Sync`, as any allocating thread may call it.

## Limiting a heap

The heap never refuses an allocation and never collects by itself on a level. A limit is a `Rising` hook on the first unit
*past* what the program may take (here with a lower level as a warning), and a decision at the safe point:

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

Two details matter here:

- **Collect, then judge.** Usage counts garbage. `collect` also keeps empty blocks as spares, which stay in `total`, so either
  call `shrink` as above or judge by `effective`.
- **Wait anew when usage stays up.** If the program goes on although usage is still at the level, `Rising` is silent until usage
  has been below it. Call `set_su_level` with the new level, or with the same one to be told again at the next look.

## Coming from `set_limit`

Storage units take the place of the byte limit of 0.7:

| 0.7 | Now |
| --- | --- |
| `heap.on_limit(hook)` and `heap.set_limit(Some(bytes))` | `heap.watch_su(n, trigger, &levels, hook)` with `Rising` on `Total` and one level, `bytes / BYTES_PER_SU + 1` |
| `set_limit(Some(bytes))` to arm it again | `set_su_level(n, 0, Some(..))`; not needed after usage went below the level |
| `set_limit(None)` | `set_su_level(n, 0, None)` |

The limit was exact to the byte and fell silent after one call. A level is a whole number of units: when `bytes` is not one,
round it up first, or the hook is called up to one unit early.
