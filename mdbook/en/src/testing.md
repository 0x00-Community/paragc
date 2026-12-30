# Testing and Miri

## Test files

| File | Covers |
| --- | --- |
| `tests/gc.rs` | the private heap: survival, finalization counts, threads, large objects, deep structures, concurrent marking and sweeping, evacuation, young collections, reference counting, shrinking, serial drop |
| `tests/weak.rs` | weak references through every kind of collection, the read barrier during concurrent marking |
| `tests/word.rs` | `WordSlot` through full, young and concurrent collections |
| `tests/handle.rs` | handles: objects moving under them in every young mode, old holders without a barrier, entry reuse, concurrent marking, ids turned back into handles |
| `tests/scope.rs` | nested scopes: collecting inside a scope, carrying objects out between inner scopes |
| `tests/image.rs` | heaps in files: written, opened by other processes and at other addresses, refused when damaged or of other types; fat pointers |
| `tests/ephemeron.rs`, `tests/snapshot.rs`, `tests/storageunit.rs`, `tests/external.rs` | ephemerons, snapshots, storage units, bytes charged from outside |
| `tests/leaks.rs`, `tests/liveness.rs`, `tests/barrier.rs`, `tests/out_of_memory.rs`, `tests/threads.rs` | nothing leaks, nothing alive is lost, the write barrier, running out of memory or threads |

The README's verification table lists every test and what it checks. Two `compile_fail` doc tests on `Scope` check
the borrow rules: a `ScopeLocal` used after a collection in its scope, and an object of one heap written into another's.

## Running them

```sh
cargo test --test gc -- --exact <name>
```

Tests that need another process start their own program again with a task in the environment (`tests/image.rs`).

## Miri

Every test also runs under Miri, with both Stacked Borrows and Tree Borrows (scaled down under `cfg(miri)`):

```sh
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks" cargo +nightly miri test --test gc -- --exact <name>
MIRIFLAGS="-Zmiri-permissive-provenance -Zmiri-ignore-leaks -Zmiri-tree-borrows" cargo +nightly miri test --test gc -- --exact <name>
```

- Miri cannot map files, so the tests of heaps in files (`tests/image.rs`) are left out there.
- `-Zmiri-ignore-leaks` is needed because crossbeam-epoch's global collector still holds deferred garbage at exit.
- At 4 collector threads Stacked Borrows reports a violation inside crossbeam-epoch itself, so tests use 2 under Miri.
  A few concurrent tests still hit it under Stacked Borrows and are clean under Tree Borrows.
