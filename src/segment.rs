//! The memory of one heap: a [`Segment`], one stretch of addresses, which may be a file.
//!
//! Three kinds: memory of this process alone; a file mapped as it is, so that what is in the heap is in the file ([`Segment::create`], [`Segment::open`]); and a file mapped for reading, where what is
//! written stays with the process ([`Segment::load`]). A file belongs to its path and to no process: it is there until it is deleted, whoever made it. On Linux one in `/dev/shm` never goes to a disk.
//!
//! The file is the memory from its start on, followed by the tables that say what is where ([`crate::Heap::dump`]). It begins with a [`Head`], which says where the memory was mapped: mapped there again
//! its addresses are right as they are. While a process has the heap in the file open for writing, the head says that the file is not complete, and a `flock` that the kernel takes back however the process
//! ends keeps others out.
//!
//! Addresses are reserved at the start and cost nothing; memory is taken as it is needed ([`Segment::commit`]).
#![cfg(all(filed, not(miri)))]
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::ptr::NonNull;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use crate::layout::{BLOCK, GRANULE, HEADER, LINE};

/// Segments are aligned to this and files mapped in such units: a multiple of the page size (4 or 16 KiB) everywhere
const PAGE: usize = 64 * 1024;
/// With fewer addresses than this left there is no use in going on
const LEAST: usize = 4 << 20;
/// Do not replace what is mapped at a wanted address. macOS has no such flag, but there an address without `MAP_FIXED` is a hint, which replaces nothing either
#[cfg(target_os = "linux")]
const NO_REPLACE: libc::c_int = libc::MAP_FIXED_NOREPLACE;
#[cfg(target_os = "macos")]
const NO_REPLACE: libc::c_int = 0;

/// What gives memory back
#[cfg(target_os = "linux")]
const ADVICE: libc::c_int = libc::MADV_DONTNEED;
#[cfg(target_os = "macos")]
const ADVICE: libc::c_int = libc::MADV_FREE_REUSABLE;

/// Recognizes a heap's file, and that this machine reads numbers the way they are written there
const MAGIC: u64 = u64::from_ne_bytes(*b"paragcH2");
/// What everything in the file is laid out by
const LAYOUT: u64 = (BLOCK as u64) << 32 | (LINE as u64) << 16 | (GRANULE as u64) << 12 | (HEADER as u64) << 4 | size_of::<usize>() as u64;

/// The start of a heap's file.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Head {
    magic: u64,
    layout: u64,
    /// [`Segment::id`]
    id: u64,
    /// Where the memory was mapped when the file was written
    pub base: u64,
    /// Bytes of memory in the file; the tables follow. 0 while the file is not complete
    pub end: u64,
    /// Bytes of the tables
    pub tables: u64,
    /// Checksum of the tables
    pub sum: u64,
}

impl Head {
    pub fn new(id: u32, base: NonNull<u8>) -> Self {
        Self { magic: MAGIC, layout: LAYOUT, id: id.into(), base: base.addr().get() as u64, end: 0, tables: 0, sum: 0 }
    }

    fn read(file: &File) -> io::Result<Self> {
        let mut words = [0u8; size_of::<Self>()];
        file.read_exact_at(&mut words, 0)?;
        // SAFETY: a Head is seven words, and any values are valid
        let head = unsafe { core::mem::transmute::<[u8; size_of::<Self>()], Self>(words) };
        if head.magic != MAGIC {
            return Err(invalid("not the file of a heap"));
        }
        if head.layout != LAYOUT {
            return Err(invalid("the heap in this file is laid out in another way"));
        }
        if head.end == 0 {
            return Err(invalid("the heap in this file was not saved"));
        }
        let whole = head.end.is_multiple_of(BLOCK as u64) && head.end.checked_add(head.tables).is_some_and(|len| file.metadata().is_ok_and(|m| m.len() >= len));
        if whole && u32::try_from(head.id).is_ok() { Ok(head) } else { Err(invalid("the file of this heap is damaged")) }
    }

    pub fn write(&self, file: &File) -> io::Result<()> {
        // SAFETY: a Head is seven words without padding
        let bytes = unsafe { core::slice::from_raw_parts((&raw const *self).cast::<u8>(), size_of::<Self>()) };
        file.write_all_at(bytes, 0)
    }
}

pub fn invalid(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// What is behind the addresses.
enum Backing {
    Memory,
    /// The file is the memory
    Shared(File),
    /// The file is what the memory was at first
    Private(File),
}

/// The memory of one heap. Make a heap in a new one with [`crate::Heap::new_in`], and get the heap in a saved one with [`crate::Heap::open`].
///
/// It has a number, the heap's, by which pointers from other heaps ([`crate::Fat`]) name it; it is kept in the file. Whoever makes the segments sees to it that heaps that know of each other have different ones.
pub struct Segment {
    base: NonNull<u8>,
    size: usize,
    id: u32,
    backing: Backing,
    /// Of a saved heap, as read from the file
    head: Option<Head>,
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
        Self::reserve(id, None)
    }

    /// A new file at `path` (mode 0600), which must not exist. It holds the heap once that is saved ([`crate::Heap::save`]).
    pub fn create(path: &Path, id: u32) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(path)?;
        Self::lock(&file, libc::LOCK_EX)?;
        let segment = Self::reserve(id, None)?;
        Head::new(id, segment.base).write(&file)?;
        segment.shared(file)
    }

    /// The file of a saved heap, to go on with: from [`crate::Heap::open`] on the file is not complete until the heap is saved again. Fails with `WouldBlock` while another process, or another segment
    /// of this one, has it open.
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Self::lock(&file, libc::LOCK_EX)?;
        let head = Head::read(&file)?;
        let segment = Self::reserve(Self::id_in(&head), Some(&head))?;
        segment.shared(file)
    }

    /// The file of a saved heap, as something to start from: the file stays as it is, and any number of processes can do this at once. What is not written to is shared among them.
    pub fn load(path: &Path) -> io::Result<Self> {
        let file = File::open(path)?;
        Self::lock(&file, libc::LOCK_SH)?;
        let head = Head::read(&file)?;
        let mut segment = Self::reserve(Self::id_in(&head), Some(&head))?;
        segment.map(&file, usize::try_from(head.end).expect("less than the size"), libc::MAP_PRIVATE)?;
        segment.backing = Backing::Private(file);
        Ok(segment)
    }

    fn id_in(head: &Head) -> u32 {
        u32::try_from(head.id).expect("checked when read")
    }

    fn lock(file: &File, how: libc::c_int) -> io::Result<()> {
        // SAFETY: the descriptor is valid; flock concerns only this open file
        if unsafe { libc::flock(file.as_raw_fd(), how | libc::LOCK_NB) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// The heap is in the file from now on.
    fn shared(mut self, file: File) -> io::Result<Self> {
        // All of it a hole at first; growing it later would mean agreeing on its length
        file.set_len(self.size as u64)?;
        self.map(&file, self.size, libc::MAP_SHARED)?;
        self.backing = Backing::Shared(file);
        Ok(self)
    }

    /// As many addresses as there are to be had, up to [`Segment::MOST`]: where they are limited (`ulimit -v`), half of what is left at most. For a saved heap where it was, if that is free.
    fn reserve(id: u32, head: Option<&Head>) -> io::Result<Self> {
        let need = head.map_or(LEAST, |h| usize::try_from(h.end).unwrap_or(usize::MAX)).max(LEAST);
        let want = head.and_then(|h| usize::try_from(h.base).ok()).filter(|at| *at != 0 && at.is_multiple_of(PAGE));
        let mut size = Self::MOST;
        let mut base = Self::inaccessible(size, want);
        while base.is_none() && size / 2 >= need {
            size /= 2;
            // Leave as much again to others
            base = Self::inaccessible(2 * size, None).and_then(|p| {
                // SAFETY: just reserved
                unsafe { libc::munmap(p.as_ptr().cast(), 2 * size) };
                Self::inaccessible(size, want)
            });
        }
        let base = base.filter(|_| size >= need).ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "not enough addresses for a heap"))?;
        // Addresses in objects are made pointers again
        let _ = base.as_ptr().expose_provenance();
        Ok(Self { base, size, id, backing: Backing::Memory, head: head.copied() })
    }

    /// `size` inaccessible addresses, at `want` if they are free there, and aligned to a [`PAGE`].
    fn inaccessible(size: usize, want: Option<usize>) -> Option<NonNull<u8>> {
        const FLAGS: libc::c_int = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        if let Some(want) = want {
            let at = core::ptr::with_exposed_provenance_mut::<libc::c_void>(want);
            // SAFETY: a new mapping, which replaces none (see NO_REPLACE)
            let raw = unsafe { libc::mmap(at, size, libc::PROT_NONE, FLAGS | NO_REPLACE, -1, 0) };
            if raw == at {
                return NonNull::new(raw.cast());
            }
            if raw != libc::MAP_FAILED {
                // SAFETY: just mapped, somewhere else
                unsafe { libc::munmap(raw, size) };
            }
        }
        // SAFETY: a new anonymous inaccessible mapping that touches no existing memory
        let raw = unsafe { libc::mmap(core::ptr::null_mut(), size + PAGE, libc::PROT_NONE, FLAGS, -1, 0) };
        if raw == libc::MAP_FAILED {
            return None;
        }
        let raw = raw.cast::<u8>();
        let head = raw.align_offset(PAGE);
        let base = raw.wrapping_add(head);
        // SAFETY: both pieces are inside the mapping just made and outside [base, base + size)
        unsafe {
            if head > 0 {
                libc::munmap(raw.cast(), head);
            }
            libc::munmap(base.wrapping_add(size).cast(), PAGE - head);
        }
        NonNull::new(base)
    }

    /// Put the first `len` bytes of `file` at the start.
    fn map(&mut self, file: &File, len: usize, how: libc::c_int) -> io::Result<()> {
        // SAFETY: replaces only this segment's own reservation, which is not in use yet
        let p = unsafe { libc::mmap(self.base.as_ptr().cast(), len, libc::PROT_READ | libc::PROT_WRITE, how | libc::MAP_FIXED, file.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// The number of the heap in it.
    pub fn id(&self) -> u32 {
        self.id
    }

    pub(crate) fn is_saved(&self) -> bool {
        self.head.is_some()
    }

    pub(crate) fn base(&self) -> NonNull<u8> {
        self.base
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// The saved heap's head and tables, checked to be what was written; None in a new segment.
    pub(crate) fn saved(&self) -> io::Result<Option<(Head, Vec<u8>)>> {
        let (Some(head), Backing::Shared(file) | Backing::Private(file)) = (self.head, &self.backing) else { return Ok(None) };
        let mut tables = vec![0; usize::try_from(head.tables).map_err(|_| invalid("the file of this heap is damaged"))?];
        file.read_exact_at(&mut tables, head.end)?;
        Ok(Some((head, tables)))
    }

    /// The file the heap is in, for one that is written to.
    pub(crate) fn file(&self) -> Option<&File> {
        if let Backing::Shared(file) = &self.backing { Some(file) } else { None }
    }

    /// Make `[offset, offset + len)` usable: zeroed memory, taken as it is written. What is usable already keeps its contents.
    pub(crate) fn commit(&self, offset: usize, len: usize) -> io::Result<()> {
        if len == 0 {
            return Ok(());
        }
        let done = match &self.backing {
            #[cfg(target_os = "linux")]
            Backing::Shared(file) => {
                let (offset, len) = (i64::try_from(offset).expect("inside the segment"), i64::try_from(len).expect("inside the segment"));
                // SAFETY: only takes memory for a part of the file, so that a lack of it shows here and not as a signal later
                unsafe { libc::fallocate(file.as_raw_fd(), 0, offset, len) }
            }
            #[cfg(target_os = "macos")]
            Backing::Shared(_) => 0,
            // SAFETY: inside the segment, of which only parts not in use yet change
            Backing::Memory | Backing::Private(_) => unsafe { libc::mprotect(self.base.as_ptr().wrapping_add(offset).cast(), len, libc::PROT_READ | libc::PROT_WRITE) },
        };
        if done == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// What was written to the first `len` bytes is in the file.
    pub(crate) fn sync(&self, len: usize) -> io::Result<()> {
        // SAFETY: a usable part of the segment
        if self.file().is_some() && unsafe { libc::msync(self.base.as_ptr().cast(), len, libc::MS_SYNC) } != 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// Give the memory of `[at, at + len)` back to the system; its contents are lost. Best effort: it stays where the system or the file system cannot.
    ///
    /// Of a file a hole is punched. Of memory on macOS, where `MADV_DONTNEED` frees nothing, `MADV_FREE_REUSABLE` takes the pages off the process's footprint at once (the kernel reclaims them under
    /// pressure; resident size falls then), which [`Segment::reuse`] undoes, as macOS's malloc does.
    /// SAFETY (caller): the range is usable, inside the segment, and nothing in it is still needed.
    pub(crate) unsafe fn discard(&self, at: NonNull<u8>, len: usize) {
        if let Backing::Shared(file) = &self.backing {
            let offset = at.addr().get() - self.base.addr().get();
            let (offset, len) = (i64::try_from(offset).expect("inside the segment"), i64::try_from(len).expect("inside the segment"));
            #[cfg(target_os = "linux")]
            // SAFETY: only drops this part of the file's contents
            unsafe {
                libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, offset, len)
            };
            #[cfg(target_os = "macos")]
            {
                let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: offset, fp_length: len };
                // SAFETY: as above; the argument is a valid fpunchhole_t
                unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) };
            }
            return;
        }
        // SAFETY: see above
        unsafe { libc::madvise(at.as_ptr().cast(), len, ADVICE) };
    }

    /// Before using `[at, at + len)` again, which may have been discarded as a whole (harmless when it was not).
    #[cfg_attr(not(target_os = "macos"), expect(clippy::unused_self, reason = "nothing to do on Linux"))]
    pub(crate) fn reuse(&self, at: NonNull<u8>, len: usize) {
        #[cfg(target_os = "macos")]
        if self.file().is_none() {
            // SAFETY: only counts the pages in the footprint again
            unsafe { libc::madvise(at.as_ptr().cast(), len, libc::MADV_FREE_REUSE) };
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (at, len);
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: whoever holds the segment is done with everything in it
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.size) };
        if let Backing::Shared(file) | Backing::Private(file) = &self.backing {
            // Closing it is not enough: a process being started at this moment has the descriptor until it is running
            // SAFETY: the descriptor is valid
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        }
    }
}
