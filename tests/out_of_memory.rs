//! What cannot be had is refused with an error: the process goes on, and the heap is as it was. Each case runs in a process of its own whose address space is limited.
#![cfg(target_os = "linux")]
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::process::Command;

use paragc::{AllocError, Heap, ScopeGlobal, Slot, Trace, Tracer, brand};

const CASE: &str = "PARAGC_OUT_OF_MEMORY_CASE";
/// Room for the process, a pool and a few chunks of blocks, but not for what the cases ask for
const ROOM: u64 = 1 << 30;
const LARGE: usize = 2 << 30;

struct Bytes;

// SAFETY: no pointers
unsafe impl Trace for Bytes {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

fn a_large_object_is_refused() {
    Heap::new(NonZeroUsize::MIN, |mut heap| {
        for _ in 0..3 {
            heap.scope(|s| {
                let refused = s.try_alloc_tail(Bytes, LARGE, |_| unreachable!("there is nothing to fill"));
                assert!(matches!(refused.err(), Some(AllocError::OutOfMemory { bytes }) if bytes >= LARGE));
                assert_eq!(s.effective(), 0, "nothing was counted");
                (0..1000).for_each(|_| _ = s.alloc_tail(Bytes, 100, |t| t.fill(MaybeUninit::new(0))));
            });
            heap.collect();
            assert_eq!(heap.effective(), 0);
        }
    });
}

#[cfg(feature = "crossheap")]
fn address_space_for_cross_heaps_is_refused() {
    let refused = [paragc::CrossHeapSpace::reserve(), paragc::CrossHeapSpace::reserve_fixed()].map(|space| space.err().expect("the region is larger than the room").kind());
    assert_eq!(refused, [std::io::ErrorKind::OutOfMemory; 2]);
    a_large_object_is_refused();
}

#[derive(Trace)]
struct Link<'heap, 'scope>(Slot<'heap, 'scope, Link<'heap, 'scope>>);

brand!(LinkB = for<'heap, 'scope> Link<'heap, 'scope>);

fn collector_threads() -> usize {
    let names = std::fs::read_dir("/proc/self/task").unwrap().filter_map(|t| std::fs::read_to_string(t.ok()?.path().join("comm")).ok());
    names.filter(|n| n.starts_with("paragc-")).count()
}

/// Leaves room for a few stacks: a collection goes on with the threads it gets, and has the others once there is room again.
fn threads_are_refused() {
    const MOST: usize = 16;
    const LISTS: usize = 400;
    const LINKS: usize = 10_000;
    const STACKS: u64 = 24 << 20;
    let limit = |bytes| {
        let room = libc::rlimit { rlim_cur: bytes, rlim_max: ROOM };
        // SAFETY: plain values
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const room) }, 0);
    };
    Heap::new(NonZeroUsize::new(MOST).unwrap(), |mut heap| {
        let lists: Vec<ScopeGlobal<'_, '_, LinkB>> = heap.scope_shared(|s| (0..LISTS).map(|_| s.global((1..LINKS).fold(s.alloc(Link(Slot::default())), |head, _| s.alloc(Link(head.into()))))).collect());
        let pages: u64 = std::fs::read_to_string("/proc/self/statm").unwrap().split(' ').next().unwrap().parse().unwrap();
        limit(pages * 4096 + STACKS);
        for _ in 0..3 {
            heap.mark_concurrently();
            heap.collect();
        }
        let few = collector_threads();
        limit(ROOM);
        assert!(few < MOST - 1, "some were refused: there are {few}");
        heap.collect();
        assert_eq!(collector_threads(), MOST - 1, "the others start when there is room");
        heap.scope(|s| {
            for list in &lists {
                let mut at = Some(s.scope_in(list));
                let mut n = 0;
                while let Some(link) = at {
                    (n, at) = (n + 1, link.0.get());
                }
                assert_eq!(n, LINKS);
            }
        });
    });
}

/// Runs `body` with [`ROOM`] in a child process, which is this test again.
fn limited(name: &str, body: fn()) {
    if std::env::var_os(CASE).is_some() {
        let room = libc::rlimit { rlim_cur: ROOM, rlim_max: ROOM };
        // SAFETY: plain values
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_AS, &raw const room) }, 0);
        return body();
    }
    let ran = Command::new(std::env::current_exe().unwrap()).args([name, "--exact", "--nocapture", "--test-threads=1"]).env(CASE, "1").output().unwrap();
    assert!(ran.status.success(), "{}\n{}", ran.status, String::from_utf8_lossy(&ran.stderr));
}

#[test]
fn large_objects() {
    limited("large_objects", a_large_object_is_refused);
}

#[test]
fn collector_threads_the_system_refuses() {
    limited("collector_threads_the_system_refuses", threads_are_refused);
}

#[cfg(feature = "crossheap")]
#[test]
fn cross_heap_space() {
    limited("cross_heap_space", address_space_for_cross_heaps_is_refused);
}
