//! Memory a heap no longer needs goes back to the system: blocks freed by a collection past the ones kept for reuse, and all its blocks when the heap is dropped.
//! One test in its own binary, so that no other heap changes what the process holds while it measures.
#![cfg(all(any(target_os = "linux", target_os = "macos"), not(miri)))]
use std::num::NonZeroUsize;

use paragc::{Heap, Trace, Tracer};

const THREADS: NonZeroUsize = NonZeroUsize::new(2).unwrap();
const MIB: usize = 1 << 20;

struct Words(#[expect(dead_code, reason = "the words only take room")] [u64; 8]);

// SAFETY: no pointers
unsafe impl Trace for Words {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

/// Resident and charged (macOS: the physical footprint; Linux: resident) bytes of this process.
#[cfg(target_os = "macos")]
fn held() -> (usize, usize) {
    let mut info: libc::rusage_info_v2 = unsafe { core::mem::zeroed() };
    // SAFETY: a valid buffer of the flavour asked for
    let ok = unsafe { libc::proc_pid_rusage(libc::getpid(), libc::RUSAGE_INFO_V2, (&raw mut info).cast()) };
    assert_eq!(ok, 0);
    (usize::try_from(info.ri_resident_size).unwrap(), usize::try_from(info.ri_phys_footprint).unwrap())
}

#[cfg(not(target_os = "macos"))]
fn held() -> (usize, usize) {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap();
    let pages: usize = statm.split_whitespace().nth(1).unwrap().parse().unwrap();
    // SAFETY: no arguments to check
    let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).unwrap();
    (pages * page, pages * page)
}

fn mib(bytes: usize) -> usize {
    bytes / MIB
}

#[test]
fn memory_the_heap_no_longer_needs_goes_back_to_the_system() {
    let (rss_before, charged_before) = held();
    Heap::new(THREADS, |mut heap| {
        heap.scope(|s| {
            for _ in 0..(256 * MIB) / 72 {
                let _ = s.alloc(Words([7; 8]));
            }
        });
        let (rss, charged) = held();
        assert!(rss > rss_before + 200 * MIB, "the objects were written: {} MiB more", mib(rss - rss_before));
        assert!(charged > charged_before + 200 * MIB);
        heap.collect();
        heap.collect();
        let (_, charged) = held();
        assert!(
            charged < charged_before + 64 * MIB,
            "a collection that freed everything gives the blocks past those kept for reuse back: {} MiB still charged",
            mib(charged.saturating_sub(charged_before))
        );
    });
    let (rss, charged) = held();
    assert!(rss < rss_before + 32 * MIB, "a dropped heap leaves nothing resident: {} MiB more than before", mib(rss.saturating_sub(rss_before)));
    assert!(charged < charged_before + 32 * MIB, "{} MiB more charged than before", mib(charged.saturating_sub(charged_before)));
}
