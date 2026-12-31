//! The memory of one heap on Windows: a [`Segment`], one stretch of addresses, of this process alone. Heaps in files are for Linux and macOS (`segment.rs`).
//!
//! Addresses are reserved at the start and cost nothing; memory is taken as it is needed ([`Segment::commit`]).
use core::ffi::c_void;
use core::ptr::{NonNull, null_mut};
use std::io;

const MEM_COMMIT: u32 = 0x1000;
const MEM_RESERVE: u32 = 0x2000;
const MEM_RELEASE: u32 = 0x8000;
const PAGE_NOACCESS: u32 = 0x01;
const PAGE_READWRITE: u32 = 0x04;
/// With fewer addresses than this left there is no use in going on
const LEAST: usize = 4 << 20;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn VirtualAlloc(at: *mut c_void, len: usize, kind: u32, protect: u32) -> *mut c_void;
    fn VirtualFree(at: *mut c_void, len: usize, kind: u32) -> i32;
    fn DiscardVirtualMemory(at: *mut c_void, len: usize) -> u32;
}

/// The memory of one heap. Make a heap in a new one with [`crate::Heap::new_in`].
///
/// It has a number, the heap's, by which pointers from other heaps ([`crate::Fat`]) name it. Whoever makes the segments sees to it that heaps that know of each other have different ones.
pub struct Segment {
    base: NonNull<u8>,
    size: usize,
    id: u32,
}

// SAFETY: a range of addresses; its contents are synchronized by whoever stores them
unsafe impl Send for Segment {}
// SAFETY: as above
unsafe impl Sync for Segment {}

impl Segment {
    /// The most one can hold
    pub const MOST: usize = 16 << 30;

    /// Memory of this process alone, which ends with the heap.
    pub fn anonymous(id: u32) -> io::Result<Self> {
        let mut size = Self::MOST;
        while size >= LEAST {
            // SAFETY: a new reservation that touches no existing memory. It is aligned to 64 KiB, as all are
            let base = unsafe { VirtualAlloc(null_mut(), size, MEM_RESERVE, PAGE_NOACCESS) };
            if let Some(base) = NonNull::new(base.cast::<u8>()) {
                // Addresses in objects are made pointers again
                let _ = base.as_ptr().expose_provenance();
                return Ok(Self { base, size, id });
            }
            size /= 2;
        }
        Err(io::Error::new(io::ErrorKind::OutOfMemory, "not enough addresses for a heap"))
    }

    /// The number of the heap in it.
    pub fn id(&self) -> u32 {
        self.id
    }

    #[expect(clippy::unused_self, reason = "same signature as with files")]
    pub(crate) fn is_saved(&self) -> bool {
        false
    }

    pub(crate) fn base(&self) -> NonNull<u8> {
        self.base
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// Make `[offset, offset + len)` usable: zeroed memory, taken as it is written. What is usable already keeps its contents.
    pub(crate) fn commit(&self, offset: usize, len: usize) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        // SAFETY: inside the segment, of which only parts not in use yet change
        let at = unsafe { VirtualAlloc(self.base.as_ptr().wrapping_add(offset).cast(), len, MEM_COMMIT, PAGE_READWRITE) };
        if at.is_null() { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Give the memory of `[at, at + len)` back to the system; its contents are lost. Best effort. It stays usable, and counted against what the system has promised (the commit charge).
    /// SAFETY (caller): the range is usable, inside the segment, and nothing in it is still needed.
    #[expect(clippy::unused_self, reason = "same signature as with files")]
    pub(crate) unsafe fn discard(&self, at: NonNull<u8>, len: usize) {
        // SAFETY: see above
        unsafe { DiscardVirtualMemory(at.as_ptr().cast(), len) };
    }

    /// Before using `[at, at + len)` again: nothing to do.
    #[expect(clippy::unused_self, reason = "same signature as with files")]
    pub(crate) fn reuse(&self, _: NonNull<u8>, _: usize) {}
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: whoever holds the segment is done with everything in it
        unsafe { VirtualFree(self.base.as_ptr().cast(), 0, MEM_RELEASE) };
    }
}
