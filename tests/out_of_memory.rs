//! What cannot be had is refused with an error: the process goes on, and the heap is as it was. Each case runs in a process of its own whose address space is limited.
#![cfg(target_os = "linux")]
use std::mem::MaybeUninit;
use std::num::NonZeroUsize;
use std::process::Command;

use paragc::{AllocError, Heap, Trace, Tracer};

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

#[cfg(feature = "crossheap")]
#[test]
fn cross_heap_space() {
    limited("cross_heap_space", address_space_for_cross_heaps_is_refused);
}
