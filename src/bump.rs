//! Cutting objects from the holes of blocks, for allocation buffers and for the copies an evacuation makes.
use core::cell::Cell;
use core::ptr::null_mut;

use crate::layout::Block;

/// A bump-allocation cursor: the current block, the line to search for holes from next, and the current hole's cursor and limit.
pub struct Bump {
    block: Cell<Option<Block>>,
    line: Cell<usize>,
    cursor: Cell<*mut u8>,
    limit: Cell<*mut u8>,
    /// Where in the current hole the bytes not yet reported by [`Bump::cut`] begin, and those cut from earlier holes
    unreported: Cell<*mut u8>,
    earlier: Cell<usize>,
}

impl Default for Bump {
    fn default() -> Self {
        Self { block: Cell::default(), line: Cell::default(), cursor: Cell::new(null_mut()), limit: Cell::new(null_mut()), unreported: Cell::new(null_mut()), earlier: Cell::default() }
    }
}

impl Bump {
    /// Bytes cut since the last call.
    pub fn cut(&self) -> usize {
        let cursor = self.cursor.get();
        self.earlier.take() + (cursor.addr() - self.unreported.replace(cursor).addr())
    }

    /// Go on in the hole from `start` to `end`.
    fn enter(&self, start: *mut u8, end: *mut u8) {
        self.earlier.set(self.cut());
        self.cursor.set(start);
        self.unreported.set(start);
        self.limit.set(end);
    }

    /// Cut it from the current hole if it fits.
    pub fn fit(&self, bytes: usize) -> Option<*mut u8> {
        let cursor = self.cursor.get();
        (self.limit.get().addr() - cursor.addr() >= bytes).then(|| {
            self.cursor.set(cursor.wrapping_add(bytes));
            cursor
        })
    }

    /// If the current hole is too small, find the next hole in the current block (skipping those too small), or take a new block with `acquire` when none is left.
    pub fn take(&self, bytes: usize, epoch: u32, acquire: &impl Fn() -> Block) -> *mut u8 {
        loop {
            if let Some(p) = self.fit(bytes) {
                return p;
            }
            if let Some(b) = self.block.get()
                && let Some((start, end)) = b.hole(self.line.get(), epoch)
            {
                self.line.set(end);
                self.enter(b.line(start), b.line(end));
                continue;
            }
            self.block.set(Some(acquire()));
            self.line.set(Block::FIRST_LINE);
            self.enter(null_mut(), null_mut());
        }
    }
}
