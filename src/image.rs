//! Heaps in files: writing one ([`Heap::dump`], [`Heap::save`]) and going on with it ([`Heap::open`]).
//!
//! The file is the heap's memory as it is, each block at the place it has in the [`Segment`], followed by tables that say what is where: the epoch, the root, the types by number, the blocks, the large
//! objects and the table of handles. Nothing is translated. Where the memory cannot be mapped at the address it had, every edge is rewritten by the difference once.
//!
//! What belongs to the process that wrote it is not in the file: roots (but the one given), weak references, logs, and reference counts, which the next full collection makes anew.
use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::num::NonZeroUsize;
use core::ptr::NonNull;
use core::sync::atomic::Ordering;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::Path;

use super::Heap;
use crate::handle::RootTable;
use crate::layout::{BLOCK, Block, Header, MAX_EPOCH};
use crate::mark::{Mode, Round, Tracer};
use crate::pages::{Pages, RESERVED_BLOCKS};
use crate::queue::Worker;
use crate::segment::{Head, Segment, invalid};
use crate::sweep::Large;
use crate::sync::SegVec;
use crate::types::{TypeInfo, TypeSet};
use crate::{Brand, ScopeGlobal};

/// The tables behind the memory in the file. Places are block numbers, but for the root, which is in bytes from the start.
#[derive(Default)]
struct Tables {
    epoch: u64,
    parity: u64,
    root: u64,
    /// Number, key and name
    types: Vec<(u64, u64, String)>,
    blocks: Vec<u64>,
    /// First block, bytes
    large: Vec<(u64, u64)>,
    /// Entries in the table of handles, and the first block of each of its segments
    handles: u64,
    segments: Vec<u64>,
}

impl Tables {
    fn write(&self) -> Vec<u8> {
        let mut words = vec![self.epoch, self.parity, self.root, self.types.len() as u64];
        for (number, key, name) in &self.types {
            words.extend([*number, *key, name.len() as u64]);
            words.extend(name.as_bytes().chunks(8).map(|part| {
                let mut word = [0; 8];
                word[..part.len()].copy_from_slice(part);
                u64::from_ne_bytes(word)
            }));
        }
        words.push(self.blocks.len() as u64);
        words.extend(&self.blocks);
        words.push(self.large.len() as u64);
        words.extend(self.large.iter().flat_map(|&(at, bytes)| [at, bytes]));
        words.extend([self.handles, self.segments.len() as u64]);
        words.extend(&self.segments);
        words.into_iter().flat_map(u64::to_ne_bytes).collect()
    }

    /// None when the words end too soon or say something that cannot be.
    fn read(bytes: &[u8]) -> Option<Self> {
        let mut words = bytes.as_chunks().0.iter().copied().map(u64::from_ne_bytes);
        let mut tables = Self { epoch: words.next()?, parity: words.next()?, root: words.next()?, ..Self::default() };
        for _ in 0..words.next()? {
            let (number, key, len) = (words.next()?, words.next()?, usize::try_from(words.next()?).ok()?);
            let mut name = Vec::new();
            for _ in 0..len.div_ceil(8) {
                name.extend(words.next()?.to_ne_bytes());
            }
            name.truncate(len);
            tables.types.push((number, key, String::from_utf8(name).ok()?));
        }
        for _ in 0..words.next()? {
            tables.blocks.push(words.next()?);
        }
        for _ in 0..words.next()? {
            tables.large.push((words.next()?, words.next()?));
        }
        tables.handles = words.next()?;
        for _ in 0..words.next()? {
            tables.segments.push(words.next()?);
        }
        words.next().is_none().then_some(tables)
    }

    /// The runs of blocks in use: the first, and how many. Those of objects come first.
    fn runs(&self) -> impl Iterator<Item = (usize, usize)> {
        let blocks = self.blocks.iter().map(|&at| (at, BLOCK));
        let large = self.large.iter().map(|&(at, bytes)| (at, size(bytes)));
        let segments = self.segments.iter().enumerate().map(|(k, &at)| (at, SegVec::<crate::handle::Entry, Arc<Pages>>::layout(k).size()));
        blocks.chain(large).chain(segments).map(|(at, bytes)| (size(at), bytes.div_ceil(BLOCK)))
    }
}

/// A number from a file as a size; one that is too large is too large for everything.
fn size(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

/// Finds damage, not ill will.
fn checksum(bytes: &[u8]) -> u64 {
    bytes.chunks(8).fold(bytes.len() as u64, |sum, word| {
        let word = word.iter().fold(0u64, |w, &b| w << 8 | u64::from(b));
        (sum.rotate_left(5) ^ word).wrapping_mul(0x9e37_79b9_7f4a_7c15)
    })
}

/// Write memory that may not be initialized everywhere (padding).
/// SAFETY (caller): `[from, from + len)` can be read, and nobody writes it.
unsafe fn write_memory(file: &File, mut from: *const u8, mut len: usize, mut offset: usize) -> io::Result<()> {
    /// The most some systems take at once
    const MOST: usize = 1 << 30;
    while len > 0 {
        // SAFETY: see above
        let done = unsafe { libc::pwrite(file.as_raw_fd(), from.cast(), len.min(MOST), libc::off_t::try_from(offset).expect("inside the segment")) };
        match usize::try_from(done) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(done) => {
                from = from.wrapping_add(done);
                len -= done;
                offset += done;
            }
            Err(_) => {
                let e = io::Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
    Ok(())
}

impl<'heap> Heap<'heap> {
    /// Write the heap to a file at `path`, from which any process with the same types can go on ([`Heap::open`]), as often as it likes. A file there before is replaced, once the new one is complete.
    ///
    /// Collects first and gives back what is free. Everything alive is written; `root` is the one object that is found again when it is opened, so what it does not lead to dies at the first full collection there.
    ///
    /// # Errors
    ///
    /// `InvalidInput`, naming the type, when an object is alive whose type is not [self-contained](crate::Trace::SELF_CONTAINED); otherwise what the file system says. There is no new file then.
    ///
    /// # Panics
    ///
    /// If `root` is not of this heap.
    pub fn dump<B: Brand>(&mut self, path: &Path, root: &ScopeGlobal<'heap, '_, B>) -> io::Result<()> {
        let tables = self.tables(root)?;
        let mut new = path.as_os_str().to_owned();
        new.push(format!(".new-{:08x}", Self::any_id()));
        let file = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&new)?;
        let written = self.write_objects(&file, &tables).and_then(|()| self.complete(&file, &tables)).and_then(|()| std::fs::rename(&new, path));
        if written.is_err() {
            let _ = std::fs::remove_file(&new);
        }
        written
    }

    /// End a heap made in a file ([`Segment::create`], [`Segment::open`]) and leave it there, for [`Heap::open`]. Nothing is copied, and no object is finalized. Otherwise as [`Heap::dump`].
    ///
    /// A heap that is dropped without this, or whose process ends, leaves a file that cannot be opened.
    ///
    /// # Errors
    ///
    /// As [`Heap::dump`], and `Unsupported` when the heap is not in a file. The heap is gone all the same.
    ///
    /// # Panics
    ///
    /// If `root` is not of this heap.
    pub fn save<B: Brand>(mut self, root: &ScopeGlobal<'heap, '_, B>) -> io::Result<()> {
        if self.pages.memory().file().is_none() {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "this heap is not in a file"));
        }
        let tables = self.tables(root)?;
        let pages = Arc::clone(&self.pages);
        let file = pages.memory().file().expect("looked at above");
        self.complete(file, &tables)?;
        // What is in the file now stays as it is
        self.saved = true;
        Ok(())
    }

    /// Collect, and note what is where.
    fn tables<B: Brand>(&mut self, root: &ScopeGlobal<'heap, '_, B>) -> io::Result<Tables> {
        // Garbage made during a concurrent round outlives it
        if *self.marking.get_mut() != 0 {
            self.finish_marking();
        }
        self.shrink();
        let types = &self.pages.types;
        let mut known = BTreeMap::new();
        let small = self.blocks.iter().flat_map(|b| b.objects());
        for header in small.chain(self.large.iter().map(|l| l.0.as_ptr().cast_const())) {
            // SAFETY: what is left after a collection is alive, and &mut self ⇒ nobody else uses the heap
            let object = unsafe { &*header };
            let info = object.info(types);
            if !info.self_contained {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("a heap with a {} in it cannot be written to a file: it has parts outside the heap", (info.name)())));
            }
            // From another process it may have come with a second number
            // SAFETY: as above
            unsafe { object.renumber(types, info) };
            known.insert(object.number(), info);
        }
        let index = |p: *const u8| self.pages.index(NonNull::new(p.cast_mut()).expect("memory is somewhere")) as u64;
        let root = root.header(&self.roots);
        Ok(Tables {
            epoch: self.epoch.into(),
            parity: self.rc_parity.load(Ordering::Relaxed).into(),
            root: (root.addr() - self.pages.memory().base().addr().get()) as u64,
            types: known.into_iter().map(|(number, info)| (number.into(), info.key(), (info.name)().to_owned())).collect(),
            blocks: self.blocks.iter().map(|b| index(b.line(0))).collect(),
            // SAFETY: as above
            large: self.large.iter().map(|l| (index(l.0.as_ptr().cast()), unsafe { l.0.as_ref() }.bytes() as u64)).collect(),
            handles: self.handles.slots().len() as u64,
            segments: self.handles.slots().segments().map(|(p, _)| index(p.as_ptr())).collect(),
        })
    }

    /// The parts of the memory that hold something; the rest of the file is holes.
    fn write_objects(&self, file: &File, tables: &Tables) -> io::Result<()> {
        file.set_len((Self::end(tables) * BLOCK) as u64)?;
        let base = self.pages.memory().base().addr().get();
        // SAFETY: alive, as in `tables`
        let large = self.large.iter().map(|l| (l.0.cast(), unsafe { l.0.as_ref() }.bytes()));
        for (from, len) in self.blocks.iter().flat_map(|b| b.parts(self.epoch)).chain(large).chain(self.handles.slots().segments()) {
            // SAFETY: memory in use by this heap, which nobody changes meanwhile (`dump` holds it exclusively)
            unsafe { write_memory(file, from.as_ptr(), len, from.addr().get() - base) }?;
        }
        Ok(())
    }

    /// Where the memory ends in the file, in blocks.
    fn end(tables: &Tables) -> usize {
        tables.runs().map(|(at, n)| at + n).max().unwrap_or(0).max(RESERVED_BLOCKS)
    }

    /// With the memory in the file, add the tables, and only when all of that is there the head.
    fn complete(&self, file: &File, tables: &Tables) -> io::Result<()> {
        let end = (Self::end(tables) * BLOCK) as u64;
        let tables = tables.write();
        file.write_all_at(&tables, end)?;
        file.set_len(end + tables.len() as u64)?;
        self.pages.memory().sync(size(end))?;
        file.sync_all()?;
        let mut head = Head::new(self.id(), self.pages.memory().base());
        (head.end, head.tables, head.sum) = (end, tables.len() as u64, checksum(&tables));
        head.write(file)?;
        file.sync_all()
    }

    /// Go on with the heap that was written to a file ([`Heap::dump`], [`Heap::save`]), and the root it was written with. `types` are those of its objects that `B` does not lead to (see [`TypeSet`]).
    ///
    /// Takes time by the number of blocks; when the memory cannot be mapped where it was, by the number of objects.
    ///
    /// ```
    /// # #[cfg(any(target_os = "linux", target_os = "macos"))]
    /// # fn main() -> std::io::Result<()> {
    /// use paragc::{Heap, ScopeGlobal, Segment, Slot, Trace, TypeSet, brand};
    ///
    /// #[derive(Trace)]
    /// struct Node<'heap, 'scope> {
    ///     value: u64,
    ///     next: Slot<'heap, 'scope, Node<'heap, 'scope>>,
    /// }
    /// brand!(NodeB = for<'heap, 'scope> Node<'heap, 'scope>);
    ///
    /// let one = std::num::NonZeroUsize::MIN;
    /// let path = std::env::temp_dir().join(format!("paragc-doc-{}", std::process::id()));
    /// Heap::new(one, |mut heap| {
    ///     let list = heap.scope(|s| {
    ///         let last = s.alloc(Node { value: 2, next: Slot::default() });
    ///         s.global::<NodeB>(s.alloc(Node { value: 1, next: last.into() }))
    ///     });
    ///     heap.dump(&path, &list)
    /// })?;
    /// // In this process or another
    /// // SAFETY: the file is the one written above, and no other heap has this brand
    /// let (mut heap, list): (Heap, ScopeGlobal<NodeB>) = unsafe { Heap::open(one, Segment::load(&path)?, TypeSet::default()) }?;
    /// heap.scope(|s| {
    ///     let first = s.scope_in(&list);
    ///     assert_eq!((first.value, first.next.get().unwrap().value), (1, 2));
    /// });
    /// # std::fs::remove_file(&path)
    /// # }
    /// # #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    /// # fn main() {}
    /// ```
    ///
    /// # Safety
    ///
    /// The file was written by [`Heap::dump`] or [`Heap::save`] and not changed since; only accidents are looked for. While it is open through [`Segment::load`], nobody may change it either (replacing or
    /// deleting it does not). And as for [`Heap::new_unchecked`]: the caller picks the brand.
    ///
    /// # Errors
    ///
    /// `InvalidData` when the file is damaged, an object in it has a type that is not among those given (it is named) or is defined otherwise now, or the root is not a `B`; `InvalidInput` when nothing was
    /// saved in `segment`. The file is as it was.
    pub unsafe fn open<B: Brand>(threads: NonZeroUsize, segment: Segment, types: TypeSet) -> io::Result<(Self, ScopeGlobal<'heap, 'heap, B>)> {
        let damaged = || invalid("the file of this heap is damaged");
        let (was, tables) = segment.saved()?.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "there is no saved heap in this segment"))?;
        if checksum(&tables) != was.sum {
            return Err(damaged());
        }
        let tables = Tables::read(&tables).ok_or_else(damaged)?;
        let epoch = u32::try_from(tables.epoch).ok().filter(|&e| 0 < e && e < MAX_EPOCH).ok_or_else(damaged)?;
        let root_type = TypeInfo::of::<B::Of<'static, 'static>>();
        let types = types.with::<B::Of<'static, 'static>>();
        let mut pages = Pages::new(segment);
        for (number, key, name) in &tables.types {
            let info = types.find(*key).ok_or_else(|| invalid(format!("the heap in this file has objects of type {name}, which is not among the types given or was defined otherwise")))?;
            if !pages.types.place(size(*number), info) {
                return Err(damaged());
            }
        }
        let objects = tables.runs().take(tables.blocks.len() + tables.large.len()).fold(0usize, |sum, (_, n)| sum.saturating_add(n));
        if !pages.occupy(tables.runs(), objects, size(was.end) / BLOCK)? || tables.root >= was.end {
            return Err(damaged());
        }
        let base = pages.memory().base();
        // SAFETY: inside the memory that is in the file
        let root = unsafe { base.add(size(tables.root)) }.cast::<Header>();
        // SAFETY: the file is as it was written, so there is an object
        if !unsafe { root.as_ref() }.info(&pages.types).is(root_type) {
            return Err(invalid(format!("the root in this file is not a {}", (root_type.name)())));
        }
        // From here on the file changes, if it is written to at all
        if let Some(file) = pages.memory().file() {
            Head::new(pages.id(), base).write(file)?;
        }
        let mut heap = Self::build(threads, pages);
        heap.epoch = epoch;
        *heap.rc_parity.get_mut() = tables.parity != 0;
        heap.restore(&tables);
        let delta = base.addr().get().wrapping_sub(size(was.base)).cast_signed();
        if delta != 0 {
            heap.shift(delta);
        }
        let root = ScopeGlobal::new(&heap.roots, root.as_ptr());
        Ok((heap, root))
    }

    /// Take up the blocks, large objects and handles that are in the memory.
    fn restore(&mut self, tables: &Tables) {
        let mut small = 0;
        for &at in &tables.blocks {
            // SAFETY: a block of this heap as it was when saved
            let (block, free) = unsafe { Block::restore(self.pages.block(size(at)), self.epoch) };
            small += block.live_since_sweep().unwrap_or(0);
            self.blocks.push(block);
            if free && block.list() {
                self.available.push(block);
            }
        }
        let large = tables.large.iter().map(|&(_, bytes)| size(bytes)).sum();
        self.large.extend(tables.large.iter().map(|&(at, _)| Large(self.pages.block(size(at)).cast())));
        self.units.footprint().small_made(small);
        self.units.footprint().large_made(large);
        self.sweeper.resume(small + large);
        let segments = tables.segments.iter().map(|&at| self.pages.block(size(at)));
        // SAFETY: as above
        self.handles = RootTable::over(unsafe { SegVec::restore(Arc::clone(&self.pages), segments, size(tables.handles)) });
    }

    /// The memory is `delta` bytes further on than when it was written: rewrite every address in it.
    fn shift(&mut self, delta: isize) {
        for entry in self.handles.slots().iter() {
            let header = entry.load();
            if !header.is_null() {
                entry.store(header.wrapping_byte_offset(delta));
            }
        }
        let types = &self.pages.types;
        // Nothing is marked, so nothing is queued
        let work = Worker::new_lifo();
        let mut t = Tracer::new(&work, Round::new(types, self.epoch), Mode::Shift(delta));
        for header in self.blocks.iter().flat_map(|b| b.objects()).chain(self.large.iter().map(|l| l.0.as_ptr().cast_const())) {
            // SAFETY: an object of this heap, held exclusively
            unsafe { Header::visit(header, types, &mut t) };
        }
    }
}
