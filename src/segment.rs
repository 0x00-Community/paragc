//! Shared memory (Linux and macOS) that belongs to its name and to no process: [`Segment`].
//!
//! A segment is a file: on Linux best on a shared-memory file system (`/dev/shm`), which keeps it in memory only; on macOS, which has none, an ordinary file, whose pages the system also writes to disk. Processes create, open, use and leave it; none of them owns it, and it stays when all of them are gone, however they went. Only
//! [`Segment::unlink`] ends it, as with any file: the names go at once, the memory when the last process mapping it lets go. This layer knows nothing of what is stored inside, nor of collections.
//!
//! The region ([`Region`]): every process reserves an equally sized range of addresses aligned to its own size and cuts it into fixed-size windows by segment number; segment k is always mapped at window k.
//! Reserving takes only address space (`PROT_NONE` + `MAP_NORESERVE`), no memory.
//!
//! Names ([`Names`]): numbers are unique within a directory. The marker file `.paragc-<number>` holds the name of the segment's file, and changes only under its `flock` (after locking, check that the path is still
//! this file and was not deleted and recreated), which the kernel releases when a process is killed. A new segment is made under the lock as `.paragc-<number>.new`; when its contents are complete the marker is written and
//! the file linked at its path, which either happens or does not. What a killed creator leaves is cleared by the next one to claim the number. So nobody ever opens a half-made segment, and a marker naming no segment of its number is stale, whoever left it behind: no process has to be asked whether it is still alive.
#![cfg(all(mapped, not(miri)))]
use core::mem::offset_of;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The unit in which segments get memory and are laid out: a multiple of the page size (4 or 16 KiB) and of the granularity of mappings (64 KiB on Windows) everywhere, so that a segment's file does not depend on the system
const PAGE: usize = 64 * 1024;
/// Do not replace what is mapped at a fixed address. macOS has no such flag, but there an address without `MAP_FIXED` is a hint, which replaces nothing either
#[cfg(target_os = "linux")]
const NO_REPLACE: libc::c_int = libc::MAP_FIXED_NOREPLACE;
#[cfg(target_os = "macos")]
const NO_REPLACE: libc::c_int = 0;

/// A stretch of addresses for one process alone, without a file. Memory is taken for parts of it when they are needed ([`Reservation::commit`]); until then it costs nothing.
pub struct Reservation {
    base: NonNull<u8>,
    size: usize,
}

// SAFETY: just a range of addresses; its contents are synchronized by whoever stores them
unsafe impl Send for Reservation {}
// SAFETY: as above
unsafe impl Sync for Reservation {}

impl Default for Reservation {
    /// As many addresses as there are to be had, up to [`Reservation::MOST`]: where they are limited (`ulimit -v`), half of what is left at most.
    fn default() -> Self {
        let mut size = Self::MOST;
        let mut base = Self::reserve(size);
        while base.is_none() && size > Self::LEAST {
            size /= 2;
            // Leave as much again to others
            base = Self::reserve(2 * size).and_then(|p| {
                // SAFETY: just reserved
                unsafe { libc::munmap(p.as_ptr().cast(), 2 * size) };
                Self::reserve(size)
            });
        }
        let base = base.unwrap_or_else(|| std::alloc::handle_alloc_error(core::alloc::Layout::new::<[u8; Self::LEAST]>()));
        Self { base, size }
    }
}

impl Reservation {
    /// The most one can hold
    pub const MOST: usize = WINDOW;
    /// With fewer addresses than this left there is no use in going on
    const LEAST: usize = 4 << 20;

    /// `size` inaccessible addresses, aligned to a [`PAGE`].
    fn reserve(size: usize) -> Option<NonNull<u8>> {
        // SAFETY: a new anonymous inaccessible mapping that touches no existing memory
        let raw = unsafe { libc::mmap(core::ptr::null_mut(), size + PAGE, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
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

    pub fn base(&self) -> NonNull<u8> {
        self.base
    }

    pub fn size(&self) -> usize {
        self.size
    }

    /// Make `[offset, offset + len)` usable: zeroed memory, taken as it is written. What is usable already keeps its contents.
    pub fn commit(&self, offset: usize, len: usize) -> io::Result<()> {
        // SAFETY: inside the reservation, of which only parts not in use yet change
        if unsafe { libc::mprotect(self.base.as_ptr().wrapping_add(offset).cast(), len, libc::PROT_READ | libc::PROT_WRITE) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// Give the memory of `[at, at + len)` back to the system; its contents are lost. On macOS, where `MADV_DONTNEED` frees nothing, `MADV_FREE_REUSABLE` takes the pages off the process's footprint
    /// at once (the kernel reclaims them under pressure; resident size falls then), which [`Reservation::reuse`] undoes, as macOS's malloc does.
    /// SAFETY (caller): the range is usable, inside the reservation, and nothing in it is still needed.
    pub unsafe fn discard(&self, at: NonNull<u8>, len: usize) {
        #[cfg(target_os = "linux")]
        const ADVICE: libc::c_int = libc::MADV_DONTNEED;
        #[cfg(target_os = "macos")]
        const ADVICE: libc::c_int = libc::MADV_FREE_REUSABLE;
        // SAFETY: see above
        unsafe { libc::madvise(at.as_ptr().cast(), len, ADVICE) };
    }

    /// Before using `[at, at + len)` again, which may have been discarded as a whole (harmless when it was not).
    #[cfg_attr(not(target_os = "macos"), expect(clippy::unused_self, reason = "nothing to do on Linux"))]
    pub fn reuse(&self, at: NonNull<u8>, len: usize) {
        #[cfg(target_os = "macos")]
        // SAFETY: only counts the pages in the footprint again
        unsafe {
            libc::madvise(at.as_ptr().cast(), len, libc::MADV_FREE_REUSE)
        };
        #[cfg(not(target_os = "macos"))]
        let _ = (at, len);
    }
}

impl Drop for Reservation {
    fn drop(&mut self) {
        // SAFETY: whoever holds the reservation is done with everything in it
        unsafe { libc::munmap(self.base.as_ptr().cast(), self.size) };
    }
}

/// Size of one window (all the addresses of one segment)
const WINDOW: usize = 16 << 30;
/// Number of windows (the limit on segment numbers)
const WINDOWS: usize = 64;
/// The whole region; aligned to its size, so masking the low bits of any address inside gives the region's start
const REGION: usize = WINDOW * WINDOWS;

const _: () = assert!(REGION.is_power_of_two() && WINDOW.is_power_of_two());

/// The fixed-address region sits here (the same in every process, so absolute addresses stored in objects are valid in every process): at 64 TiB, aligned to the region size,
/// away from where executables, the heap and mmap usually go on x86-64 / AArch64 (48-bit virtual addresses)
const FIXED_BASE: usize = 64 << 40;

const _: () = assert!(FIXED_BASE.is_multiple_of(REGION));

/// A reserved range of addresses, cut into windows.
struct Region {
    base: NonNull<u8>,
}

// SAFETY: just a range of addresses; its contents are synchronized by whoever stores them
unsafe impl Send for Region {}
// SAFETY: as above
unsafe impl Sync for Region {}

impl Region {
    /// The start of window `k`.
    fn window(&self, k: usize) -> *mut u8 {
        self.base.as_ptr().wrapping_add(k * WINDOW)
    }
}

impl Region {
    /// Reserve the whole region: reserve twice as much to find an aligned start, then return the excess at both ends.
    fn reserve() -> io::Result<Self> {
        // SAFETY: a new anonymous inaccessible mapping that touches no existing memory
        let raw = unsafe { libc::mmap(core::ptr::null_mut(), 2 * REGION, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE, -1, 0) };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let raw = raw.cast::<u8>();
        let head = raw.align_offset(REGION);
        let base = raw.wrapping_add(head);
        // SAFETY: both pieces are inside the mapping just reserved and outside the kept [base, base + REGION)
        unsafe {
            if head > 0 {
                libc::munmap(raw.cast(), head);
            }
            libc::munmap(base.wrapping_add(REGION).cast(), REGION - head);
        }
        Ok(Self { base: NonNull::new(base).expect("mmap never returns null") })
    }

    /// Reserve the whole region at [`FIXED_BASE`]; fails if something is already mapped there (or the address space is too small).
    fn reserve_fixed() -> io::Result<Self> {
        let want = core::ptr::without_provenance_mut::<libc::c_void>(FIXED_BASE);
        // SAFETY: existing mappings are not replaced (see NO_REPLACE)
        let raw = unsafe { libc::mmap(want, REGION, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | NO_REPLACE, -1, 0) };
        if raw == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        if raw.addr() != FIXED_BASE {
            // The address was taken only as a hint (macOS, old Linux kernels): give it back
            // SAFETY: just mapped
            unsafe { libc::munmap(raw, REGION) };
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "the fixed-address region is taken"));
        }
        Ok(Self { base: NonNull::new(raw.cast()).expect("mmap never returns null") })
    }

    /// Map a file at window `k` (the whole window at once; when the file is shorter only the extended part is accessed).
    /// SAFETY (caller): window `k` is not in use.
    unsafe fn map_file(&self, k: usize, file: &File) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let at = self.window(k);
        // SAFETY: see above; MAP_FIXED only replaces this region's own reserved range
        let p = unsafe { libc::mmap(at.cast(), WINDOW, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_FIXED, file.as_raw_fd(), 0) };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// A segment without a file: the window becomes shared anonymous memory (usable within one process). SAFETY as for [`Region::map_file`].
    unsafe fn map_anonymous(&self, k: usize) -> io::Result<()> {
        let at = self.window(k);
        // SAFETY: as above
        let p = unsafe { libc::mmap(at.cast(), WINDOW, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE, -1, 0) };
        if p == libc::MAP_FAILED { Err(io::Error::last_os_error()) } else { Ok(()) }
    }

    /// The window is no longer used: turn it back into an inaccessible reservation (the addresses still belong to the region). SAFETY (caller): nobody accesses the window afterwards.
    unsafe fn unmap(&self, k: usize) {
        let at = self.window(k);
        // SAFETY: see above
        unsafe { libc::mmap(at.cast(), WINDOW, libc::PROT_NONE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_FIXED | libc::MAP_NORESERVE, -1, 0) };
    }

    /// What a new file needs before it is mapped. macOS cannot extend a file without the risk of cutting off what another process added meanwhile, so there it has its full length from the start, all of it a hole.
    fn prepare(file: &File) -> io::Result<()> {
        if cfg!(target_os = "macos") { file.set_len(WINDOW as u64) } else { Ok(()) }
    }

    /// Extend the file to cover at least `[offset, offset + len)` (it only grows; safe when several threads call at once).
    #[cfg(target_os = "linux")]
    fn commit(file: &File, offset: usize, len: usize) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let (offset, len) = (i64::try_from(offset).expect("offset within the window"), i64::try_from(len).expect("length within the window"));
        // SAFETY: only changes the file's length and allocation
        if unsafe { libc::fallocate(file.as_raw_fd(), 0, offset, len) } == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
    }

    /// The file covers the window already ([`Region::prepare`]); its pages are allocated as they are written.
    #[cfg(target_os = "macos")]
    #[expect(clippy::unnecessary_wraps, reason = "same signature as on Linux")]
    fn commit(_: &File, _: usize, _: usize) -> io::Result<()> {
        Ok(())
    }

    /// Punch a hole in the file over `[offset, offset + len)` (the length stays; it reads as zeros afterwards). Best effort: left alone on failure.
    fn punch(file: &File, offset: usize, len: usize) {
        use std::os::fd::AsRawFd;
        let (Ok(offset), Ok(len)) = (i64::try_from(offset), i64::try_from(len)) else { return };
        #[cfg(target_os = "linux")]
        // SAFETY: only discards this part of the file's contents
        unsafe {
            libc::fallocate(file.as_raw_fd(), libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE, offset, len)
        };
        #[cfg(target_os = "macos")]
        {
            let hole = libc::fpunchhole_t { fp_flags: 0, reserved: 0, fp_offset: offset, fp_length: len };
            // SAFETY: as above; the argument is a valid fpunchhole_t
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_PUNCHHOLE, &raw const hole) };
        }
    }

    /// Give `[at, at + len)` of shared anonymous memory back to the system (it reads as zeros afterwards). Best effort.
    fn remove(at: *mut u8, len: usize) {
        #[cfg(target_os = "linux")]
        // SAFETY: the caller passes a range within one of this region's windows that holds nothing still needed
        unsafe {
            libc::madvise(at.cast(), len, libc::MADV_REMOVE)
        };
        #[cfg(target_os = "macos")]
        // SAFETY: as above; new memory takes the place of the old in one step
        unsafe {
            libc::mmap(at.cast(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED | libc::MAP_ANONYMOUS | libc::MAP_FIXED, -1, 0)
        };
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: the whole region belongs to it, and the segments in its windows are all dropped (they hold the region's Arc)
        unsafe { libc::munmap(self.base.as_ptr().cast(), REGION) };
    }
}

/// Segment magic: recognizes a paragc segment with a matching header version
const MAGIC: u64 = u64::from_le_bytes(*b"paragcS1");
/// Bytes the segment header takes at the start of the window; what is stored in the segment starts here
const HEADER_BYTES: usize = 64;

/// The start of every segment. Shared across processes, so all atomic; only `unlinked` changes after creation.
#[repr(C)]
struct SegmentHeader {
    magic: AtomicU64,
    /// Window size (what is inside is laid out by it)
    window: AtomicU64,
    /// Segment number = window number
    number: AtomicU64,
    /// Identity: a random 64-bit number chosen at creation. Numbers and paths are reused, identities are not
    incarnation: AtomicU64,
    /// Non-zero: the names are gone ([`Segment::unlink`])
    unlinked: AtomicU32,
}

const _: () = assert!(size_of::<SegmentHeader>() <= HEADER_BYTES);

/// The header of a segment file, read without mapping it.
struct FileHeader {
    number: usize,
    incarnation: u64,
    unlinked: bool,
}

impl FileHeader {
    /// An error when it is not a paragc segment (magic, window size or number wrong).
    fn read(file: &File) -> io::Result<Self> {
        let mut buf = [0u8; size_of::<SegmentHeader>()];
        file.read_exact_at(&mut buf, 0)?;
        let u64_at = |o: usize| u64::from_le_bytes(buf[o..o + size_of::<u64>()].try_into().expect("8 bytes"));
        let u32_at = |o: usize| u32::from_le_bytes(buf[o..o + size_of::<u32>()].try_into().expect("4 bytes"));
        if u64_at(offset_of!(SegmentHeader, magic)) != MAGIC || u64_at(offset_of!(SegmentHeader, window)) != WINDOW as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "not a paragc segment, or a different layout version"));
        }
        let number = usize::try_from(u64_at(offset_of!(SegmentHeader, number))).ok().filter(|&k| k < WINDOWS).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "segment number beyond the window count"))?;
        Ok(Self { number, incarnation: u64_at(offset_of!(SegmentHeader, incarnation)), unlinked: u32_at(offset_of!(SegmentHeader, unlinked)) != 0 })
    }
}

/// Marker file name prefix: `.paragc-<number>`; the content is the name of the segment's file in the same directory
const MARKER_PREFIX: &str = ".paragc-";

/// The segments named in one directory.
struct Names<'d> {
    dir: &'d Path,
}

impl<'d> Names<'d> {
    /// The names in the directory containing segment file `path`.
    fn of(path: &'d Path) -> Self {
        Self { dir: path.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new(".")) }
    }

    fn marker(&self, k: usize) -> PathBuf {
        self.dir.join(format!("{MARKER_PREFIX}{k}"))
    }

    /// Where the segment with number `k` is while it is made
    fn unfinished(&self, k: usize) -> PathBuf {
        self.dir.join(format!("{MARKER_PREFIX}{k}.new"))
    }

    /// Open and lock the marker of number `k` (`create`: make an empty one if missing; otherwise NotFound when missing); after locking the path must still be this file,
    /// otherwise (someone deleted it) start over. The lock is released when the file is closed.
    fn lock(&self, k: usize, create: bool) -> io::Result<File> {
        use std::os::fd::AsRawFd;
        let path = self.marker(k);
        loop {
            let f = OpenOptions::new().read(true).write(true).create(create).truncate(false).mode(0o600).open(&path)?;
            // SAFETY: the fd is valid; flock affects only this open file
            if unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX) } != 0 {
                return Err(io::Error::last_os_error());
            }
            match std::fs::metadata(&path) {
                Ok(m) if m.ino() == f.metadata()?.ino() && m.dev() == f.metadata()?.dev() => return Ok(f),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }

    /// The segment that a marker with contents `name` stands for; None when there is none (an error only when that cannot be told).
    fn named(&self, k: usize, name: &[u8]) -> io::Result<Option<FileHeader>> {
        if name.is_empty() {
            return Ok(None);
        }
        match File::open(self.dir.join(std::ffi::OsStr::from_bytes(name))).and_then(|f| FileHeader::read(&f)) {
            Ok(header) => Ok(Some(header).filter(|h| h.number == k && !h.unlinked)),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Claim number `k`, with an empty file for its segment; None when a segment has it. A stale marker is taken over.
    fn claim(&self, k: usize) -> io::Result<Option<(Claim, File)>> {
        let mut file = self.lock(k, true)?;
        let mut name = Vec::new();
        file.read_to_end(&mut name)?;
        // When it cannot be told, the number counts as taken
        if !matches!(self.named(k, &name), Ok(None)) {
            return Ok(None);
        }
        let new = self.unfinished(k);
        // Removed rather than overwritten: a creator killed right after linking it left a second name of a segment
        match std::fs::remove_file(&new) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
        let segment = OpenOptions::new().read(true).write(true).create_new(true).mode(0o600).open(&new)?;
        Ok(Some((Claim { marker: self.marker(k), file, new, published: false }, segment)))
    }

    /// Delete the names of the segment with number `k` and identity `incarnation` at `path`; NotFound when the path is no longer its. The path goes first: killed in between, only a stale marker is left.
    fn remove(&self, path: &Path, k: usize, incarnation: u64) -> io::Result<()> {
        let mut marker = match self.lock(k, false) {
            Ok(f) => Some(f),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        if FileHeader::read(&File::open(path)?)?.incarnation != incarnation {
            return Err(io::Error::new(io::ErrorKind::NotFound, "another segment has this path now"));
        }
        let mut name = Vec::new();
        if let Some(f) = &mut marker {
            f.read_to_end(&mut name)?;
        }
        std::fs::remove_file(path)?;
        if marker.is_some() {
            let _ = std::fs::remove_file(self.unfinished(k));
        }
        if path.file_name().is_some_and(|n| n.as_bytes() == name) {
            std::fs::remove_file(self.marker(k))?;
        }
        Ok(())
    }
}

/// A claimed number: its marker, locked until this is dropped. Dropped without [`Claim::publish`], the number is free again.
struct Claim {
    marker: PathBuf,
    file: File,
    /// The segment's file until it has its name
    new: PathBuf,
    published: bool,
}

impl Claim {
    /// The segment is complete: give it its names; AlreadyExists when something is at `path`.
    fn publish(mut self, path: &Path) -> io::Result<()> {
        let name = path.file_name().ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the segment's path has no file name"))?;
        self.file.set_len(0)?;
        self.file.rewind()?;
        self.file.write_all(name.as_bytes())?;
        std::fs::hard_link(&self.new, path)?;
        self.published = true;
        Ok(())
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        // Still locked: the marker is closed after this
        let _ = std::fs::remove_file(&self.new);
        if !self.published {
            let _ = std::fs::remove_file(&self.marker);
        }
    }
}

const _: () = assert!(WINDOWS <= u64::BITS as usize, "the window bitmap is one u64");

/// This process's place for segments: a reserved range of addresses (no memory) cut into windows. Segment k is mapped at window k, so an offset from the start of the range means the same in every process.
/// A process usually needs one.
#[derive(Clone)]
pub struct SegmentSpace(Arc<Space>);

impl SegmentSpace {
    /// At an address the system picks: only offsets mean the same in every process.
    pub fn reserve() -> io::Result<Self> {
        Ok(Self(Arc::new(Space { region: Region::reserve()?, fixed: false, used: AtomicU64::new(0) })))
    }

    /// At a fixed address, the same in every process: absolute addresses stored in a segment stay right in every process that maps it. A process can have only one. Fails if the address is taken.
    pub fn reserve_fixed() -> io::Result<Self> {
        Ok(Self(Arc::new(Space { region: Region::reserve_fixed()?, fixed: true, used: AtomicU64::new(0) })))
    }
}

struct Space {
    region: Region,
    /// The region sits at [`FIXED_BASE`]
    fixed: bool,
    /// Bitmap of windows in use
    used: AtomicU64,
}

impl Space {
    /// Take window `k`; false if it is already taken.
    fn claim(&self, k: usize) -> bool {
        self.used.fetch_or(1 << k, Ordering::AcqRel) & (1 << k) == 0
    }

    fn release(&self, k: usize) {
        self.used.fetch_and(!(1 << k), Ordering::AcqRel);
    }
}

/// What backs a segment.
enum Backing {
    /// A file on a shared-memory file system. Opened from a descriptor passed by someone else, it has no path
    File { file: File, path: Option<PathBuf> },
    /// Shared anonymous memory (this process only)
    Anonymous,
}

/// A piece of shared memory that belongs to its path and to no process, mapped in this one. Dropping it only takes the mapping away; the segment stays, whether the process that created it is still there or not,
/// until someone unlinks it ([`Segment::unlink`]) or the machine restarts. Until then it takes memory, used or not.
///
/// What is inside is up to the user: threads and processes sharing it must agree on how they access it, and what must outlive a process must not refer to anything outside the segment.
pub struct Segment {
    space: Arc<Space>,
    number: usize,
    backing: Backing,
}

impl Segment {
    /// The most a segment can hold, header included: the size of its window
    pub const SIZE: usize = WINDOW;
    /// Bytes at the start that belong to the segment itself; what is stored in it comes after
    pub const HEADER: usize = HEADER_BYTES;
    /// The unit in which [`Segment::commit`] gives memory
    pub const PAGE: usize = PAGE;

    /// Create a segment at `path` (mode 0600), on a shared-memory file system such as `/dev/shm`. The first page has memory and is zeroed; `init` gets the start of the window and writes what every process opening the segment must find,
    /// from [`Segment::HEADER`] to the end of that page. Only then does the segment get its names.
    pub fn create(space: &SegmentSpace, path: &Path, init: impl FnOnce(NonNull<u8>)) -> io::Result<Self> {
        let names = Names::of(path);
        for number in (0..WINDOWS).filter(|&k| space.0.claim(k)) {
            // From here on dropping it gives the window back
            let mut segment = Self { space: Arc::clone(&space.0), number, backing: Backing::Anonymous };
            let Some((claim, file)) = names.claim(number)? else { continue };
            Region::prepare(&file)?;
            segment.backing = Backing::File { file, path: Some(path.to_path_buf()) };
            segment.map()?;
            segment.format(init)?;
            claim.publish(path)?;
            return Ok(segment);
        }
        Err(io::Error::new(io::ErrorKind::OutOfMemory, "out of segment numbers (markers in this directory or windows in this region)"))
    }

    /// A segment without a file or names, for this process only; it does end with its mapping. `init` as for [`Segment::create`].
    pub fn anonymous(space: &SegmentSpace, init: impl FnOnce(NonNull<u8>)) -> io::Result<Self> {
        let number = (0..WINDOWS).find(|&k| space.0.claim(k)).ok_or_else(|| io::Error::new(io::ErrorKind::OutOfMemory, "out of windows in the region"))?;
        let segment = Self { space: Arc::clone(&space.0), number, backing: Backing::Anonymous };
        segment.map()?;
        segment.format(init)?;
        Ok(segment)
    }

    /// Open the segment at `path`. It does not matter who created it, nor whether they are still there.
    pub fn open(space: &SegmentSpace, path: &Path) -> io::Result<Self> {
        Self::from_file(space, OpenOptions::new().read(true).write(true).open(path)?, Some(path.to_path_buf()))
    }

    /// Open the segment behind a descriptor, without a path.
    pub fn open_fd(space: &SegmentSpace, fd: std::os::fd::OwnedFd) -> io::Result<Self> {
        Self::from_file(space, File::from(fd), None)
    }

    fn from_file(space: &SegmentSpace, file: File, path: Option<PathBuf>) -> io::Result<Self> {
        let header = FileHeader::read(&file)?;
        if header.unlinked {
            return Err(io::Error::new(io::ErrorKind::NotFound, "this segment was unlinked"));
        }
        if !space.0.claim(header.number) {
            return Err(io::Error::new(io::ErrorKind::AddrInUse, "this segment's window is already taken in this region"));
        }
        let segment = Self { space: Arc::clone(&space.0), number: header.number, backing: Backing::File { file, path } };
        segment.map()?;
        Ok(segment)
    }

    fn map(&self) -> io::Result<()> {
        // SAFETY: this segment took the window, and nothing in it is in use yet
        unsafe {
            match &self.backing {
                Backing::File { file, .. } => self.space.region.map_file(self.number, file),
                Backing::Anonymous => self.space.region.map_anonymous(self.number),
            }
        }
    }

    /// Write the first page of a new segment.
    fn format(&self, init: impl FnOnce(NonNull<u8>)) -> io::Result<()> {
        self.commit(0, PAGE)?;
        let incarnation = std::hash::BuildHasher::hash_one(&std::collections::hash_map::RandomState::new(), (self.number, std::process::id()));
        let header = SegmentHeader { magic: AtomicU64::new(MAGIC), window: AtomicU64::new(WINDOW as u64), number: AtomicU64::new(self.number as u64), incarnation: AtomicU64::new(incarnation), unlinked: AtomicU32::new(0) };
        // SAFETY: the first page has memory, and nobody else can reach the segment before it has a name
        unsafe { self.window().cast().write(header) };
        init(self.window());
        Ok(())
    }

    fn header(&self) -> &SegmentHeader {
        // SAFETY: the first page is mapped and has memory since creation; the header is all atomics
        unsafe { self.window().cast().as_ref() }
    }

    /// Its number, unique in its directory while it is linked: the window it is mapped at.
    pub fn number(&self) -> usize {
        self.number
    }

    /// Its identity, chosen at random at creation: numbers and paths are used again, identities are not.
    pub fn incarnation(&self) -> u64 {
        self.header().incarnation.load(Ordering::Acquire)
    }

    /// Where it is mapped: [`Segment::SIZE`] addresses, of which only what was committed ([`Segment::commit`]) may be touched.
    pub fn window(&self) -> NonNull<u8> {
        NonNull::new(self.space.region.window(self.number)).expect("the window address is non-null")
    }

    /// Mapped at the same address in every process ([`SegmentSpace::reserve_fixed`]).
    pub fn is_fixed(&self) -> bool {
        self.space.fixed
    }

    /// The file behind it (anonymous segments have none): pass its descriptor to another process through `SCM_RIGHTS`, which opens it with [`Segment::open_fd`] without access to the path.
    pub fn file(&self) -> Option<&File> {
        match &self.backing {
            Backing::File { file, .. } => Some(file),
            Backing::Anonymous => None,
        }
    }

    fn path(&self) -> Option<&Path> {
        match &self.backing {
            Backing::File { path, .. } => path.as_deref(),
            Backing::Anonymous => None,
        }
    }

    /// Give `[offset, offset + len)` memory, for every process (a file is extended; anonymous memory already is). What has memory keeps its contents; new memory is zeroed.
    pub fn commit(&self, offset: usize, len: usize) -> io::Result<()> {
        self.file().map_or(Ok(()), |file| Region::commit(file, offset, len))
    }

    /// Give `[offset, offset + len)` of the window back to the system: a hole punched in a file (the length stays and it reads as zeros), `MADV_REMOVE` for anonymous memory.
    /// Best effort: left alone when the file system does not support it (such as hugetlbfs without huge page alignment).
    pub fn punch(&self, offset: usize, len: usize) {
        match &self.backing {
            Backing::File { file, .. } => Region::punch(file, offset, len),
            Backing::Anonymous => Region::remove(self.window().as_ptr().wrapping_add(offset), len),
        }
    }

    /// It still has its names: nobody unlinked it.
    pub fn is_linked(&self) -> bool {
        self.header().unlinked.load(Ordering::Acquire) == 0
    }

    /// End the segment: delete its file and marker and tell everyone mapping it ([`Segment::is_linked`]). The memory returns to the system when the last of them lets go. Does nothing when it is unlinked already.
    pub fn unlink(&self) -> io::Result<()> {
        if !self.is_linked() {
            return Ok(());
        }
        let path = self.path().ok_or_else(|| io::Error::new(io::ErrorKind::Unsupported, "this segment was not created or opened by path"))?;
        Names::of(path).remove(path, self.number, self.incarnation())?;
        self.header().unlinked.store(1, Ordering::Release);
        Ok(())
    }

    /// As [`Segment::unlink`], for the segment at `path`, without mapping it.
    pub fn unlink_path(path: &Path) -> io::Result<()> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        let header = FileHeader::read(&file)?;
        Names::of(path).remove(path, header.number, header.incarnation)?;
        file.write_all_at(&1u32.to_le_bytes(), offset_of!(SegmentHeader, unlinked) as u64)
    }
}

impl Drop for Segment {
    fn drop(&mut self) {
        // SAFETY: the holder of the segment is done with everything in the window
        unsafe { self.space.region.unmap(self.number) };
        self.space.release(self.number);
    }
}
