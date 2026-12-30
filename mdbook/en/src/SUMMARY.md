# Summary

[Preface](README.md)

# Garbage collection

- [What a garbage collector is](gc.md)
- [The first garbage collectors](history.md)
- [The JVM's collectors](jvm.md)
- [cppgc: V8's C++ heap](cppgc.md)
- [From there to paragc](lineage.md)

# Getting started

- [What paragc is](intro.md)
- [Core principles](principles.md)
- [Quick start](quickstart.md)
- [Handles and brands](handles.md)
- [Scopes and lifetimes](scopes.md)

# The private heap

- [Blocks, lines and headers](layout.md)
- [Bit layouts](bits.md)
- [Why object addresses change](moving.md)
- [Allocation](allocation.md)
- [Storage units](storage-units.md)
- [Snapshots](snapshots.md)
- [Marking and the thread pool](marking.md)
- [Sweeping](sweeping.md)
- [Concurrent marking and sweeping](concurrent.md)
- [Evacuation](evacuation.md)
- [Young collections](young.md)
- [Reference counting](refcount.md)
- [Weak references and word slots](weak.md)

# Between heaps

- [Heaps in files, and pointers between heaps](files.md)

# Quality and roadmap

- [Testing and Miri](testing.md)
- [Benchmarks](benchmarks.md)
- [Code conventions](conventions.md)
- [Limits and open problems](limits.md)
- [Roadmap](roadmap.md)

---

[Glossary](glossary.md)
