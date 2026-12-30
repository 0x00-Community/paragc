# Preface

This book explains how [paragc](https://github.com/0x00-Community/paragc) works, from the first `alloc` to a heap in a
file that several processes use. It is written for two kinds of readers:

- **Users** who embed paragc in a Rust program (a language runtime such as [j8](https://j8.app238.com), a database, a
  graph library) and want to know what each API promises and what it costs.
- **Contributors** who want to change the collector and need the invariants that hold it together.

paragc is a tracing garbage collector with an Immix-style mark-region heap. Many threads allocate at once, collections
mark and sweep on every core, and nothing in it takes a lock.

## How to read it

| Part | What it covers |
| --- | --- |
| Garbage collection | What a garbage collector is and the concepts every collector is built from; the first collectors (1960 onwards); the JVM's collectors; cppgc, V8's C++ heap; and how paragc descends from them |
| Getting started | What paragc is, a first program, the handle types and why they carry brands |
| The private heap | The in-process heap: layout, allocation, storage units, marking, sweeping, concurrent work, evacuation, young collections, reference counting, weak references |
| Between heaps | Heaps in files, thin and fat pointers |
| Quality and roadmap | Tests, Miri, benchmarks, code rules, known limits and what comes next |

Every page states the current behaviour of the code on `main`. When a page and the code disagree, the code wins; please
open an issue or use the edit link at the top of the page.

## Versions

What came with which version is in the [roadmap](roadmap.md).

The crate is on [crates.io](https://crates.io/crates/paragc) and its API reference is on [docs.rs](https://docs.rs/paragc).
