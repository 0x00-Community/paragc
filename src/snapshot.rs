//! Heap snapshots ([`crate::Heap::snapshot`]): the objects alive, what each holds, and why it stays.
use core::ops::Range;
use std::collections::HashMap;
use std::collections::hash_map::Entry;

use crossbeam_deque::Worker;

use crate::layout::Header;
use crate::mark::{Listing, Tracer, TracerInternal};
use crate::types::Types;

/// An object of a [`Snapshot`].
#[derive(Clone, Debug)]
pub struct SnapshotObject {
    /// Where its data was. Objects move, so it tells objects apart within one snapshot only
    pub address: usize,
    /// The Rust type it was allocated with, for people to read: its form may change with the compiler
    pub type_name: &'static str,
    /// Bytes it takes in the heap, header included
    pub bytes: usize,
    /// Its part of [`Snapshot::holds`]
    holds: Range<usize>,
    /// The first object found to hold it; none for a root
    holder: Option<usize>,
}

/// What was alive in a heap at one time. Objects are numbered from 0, nearest to the roots first.
///
/// Weak references and the keys of [`crate::Ephemerons`] hold nothing, so they do not show.
#[derive(Clone, Debug, Default)]
pub struct Snapshot {
    objects: Vec<SnapshotObject>,
    holds: Vec<usize>,
    roots: Vec<usize>,
}

impl Snapshot {
    /// # Safety
    ///
    /// `roots` are live objects of one heap, which `types` belongs to, held exclusively, with no collection under way.
    pub(crate) unsafe fn take(types: &Types, roots: impl IntoIterator<Item = *const Header>) -> Self {
        let mut snapshot = Self::default();
        let mut numbers = HashMap::new();
        // Every object found, in the order of its number, with its first holder
        let mut found = Vec::new();
        let mut number = |header: *const Header, holder: Option<usize>, found: &mut Vec<_>| match numbers.entry(header) {
            Entry::Occupied(known) => *known.get(),
            Entry::Vacant(new) => {
                found.push((header, holder));
                *new.insert(found.len() - 1)
            }
        };
        snapshot.roots = roots.into_iter().map(|root| number(root, None, &mut found)).collect();
        // Tracers queue what they mark; this one marks nothing
        let work = Worker::new_lifo();
        while let Some(&(header, holder)) = found.get(snapshot.objects.len()) {
            let this = snapshot.objects.len();
            let mut listing = Listing::default();
            // SAFETY: a root, or held by a live object (see above)
            unsafe { Header::visit(header, types, &mut Tracer::listing(&work, types, &mut listing)) };
            let from = snapshot.holds.len();
            snapshot.holds.extend(listing.holds.into_iter().map(|held| number(held, Some(this), &mut found)));
            // SAFETY: as above
            let bytes = unsafe { &*header }.bytes();
            snapshot.objects.push(SnapshotObject { address: Header::data(header).addr(), type_name: listing.type_name, bytes, holds: from..snapshot.holds.len(), holder });
        }
        snapshot
    }

    pub fn objects(&self) -> &[SnapshotObject] {
        &self.objects
    }

    /// The objects held from outside the heap: once for each [`crate::ScopeGlobal`], and each [`crate::Far`] of another heap.
    pub fn roots(&self) -> &[usize] {
        &self.roots
    }

    /// What `object` holds, once for each reference.
    ///
    /// # Panics
    ///
    /// If there is no such object.
    pub fn holds(&self, object: usize) -> &[usize] {
        &self.holds[self.objects[object].holds.clone()]
    }

    /// Why `object` is alive: a shortest chain from a root to it, both included.
    ///
    /// # Panics
    ///
    /// If there is no such object.
    pub fn path_to(&self, object: usize) -> Vec<usize> {
        let mut path: Vec<_> = std::iter::successors(Some(object), |&at| self.objects[at].holder).collect();
        path.reverse();
        path
    }
}
