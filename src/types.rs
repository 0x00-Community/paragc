//! The types of the objects in a heap: headers hold a number, and this table, one per heap, says what to do with an object of that number in this process.
//!
//! A number means the same wherever the heap's memory is read: a saved heap comes with the numbers it uses and the [keys](TypeInfo::key) of their types, by which another process finds its own functions.
use alloc::boxed::Box;
use alloc::vec::Vec;
use core::any::type_name;
use core::marker::PhantomData;
use core::mem::needs_drop;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

#[cfg(feature = "std")]
use std::collections::HashMap;

use crate::Trace;
use crate::mark::Tracer;

/// What this process knows about a type.
pub struct TypeInfo {
    /// Visits the edges in the object's data: tracing (read only) or relocating (exclusive rewrite), depending on the Tracer's mode
    pub visit: unsafe fn(*mut u8, &mut Tracer<'_>),
    /// Finalizes the object's data; None when the type needs no destructor
    pub drop: Option<unsafe fn(*mut u8)>,
    pub name: fn() -> &'static str,
    /// [`Trace::NO_EDGES`]
    pub no_edges: bool,
    /// [`Trace::SELF_CONTAINED`]
    #[cfg_attr(any(not(filed), miri), expect(dead_code, reason = "only asked for heaps in files"))]
    pub self_contained: bool,
    size: usize,
    align: usize,
    describe: fn(&mut Description),
}

struct InfoOf<T>(PhantomData<T>);

impl<T: Trace> InfoOf<T> {
    const INFO: TypeInfo = TypeInfo { visit: visit_as::<T>, drop: if needs_drop::<T>() { Some(drop_as::<T>) } else { None }, name: type_name::<T>, no_edges: T::NO_EDGES, self_contained: T::SELF_CONTAINED, size: size_of::<T>(), align: align_of::<T>(), describe: T::describe };
}

impl TypeInfo {
    pub fn of<T: Trace>() -> &'static Self {
        &InfoOf::<T>::INFO
    }

    /// The same type (a type can have more than one description).
    pub fn is(&self, other: &Self) -> bool {
        core::ptr::eq(self, other) || ((self.size, self.align) == (other.size, other.align) && (self.name)() == (other.name)())
    }

    /// What tells the type in a file from others, and from what it was before its definition changed.
    #[cfg_attr(any(not(filed), miri), expect(dead_code, reason = "only asked for heaps in files"))]
    pub fn key(&self) -> u64 {
        self.description().hash
    }

    fn description(&self) -> Description {
        let mut d = Description { hash: FNV_START, edges: Vec::new() };
        // How the compiler lays out a type can change with its version
        d.text(env!("PARAGC_RUSTC"));
        d.text((self.name)());
        for n in [self.size, self.align] {
            d.bytes(&n.to_ne_bytes());
        }
        (self.describe)(&mut d);
        d
    }
}

/// SAFETY (caller): `data` points at a live `T`; in relocating mode the caller holds it exclusively (no mutators, no other collector thread touches its data)
unsafe fn visit_as<T: Trace>(data: *mut u8, t: &mut Tracer<'_>) {
    if t.relocating() {
        // SAFETY: see above
        unsafe { &mut *data.cast::<T>() }.relocate(t);
    } else {
        // SAFETY: see above
        unsafe { &*data.cast::<T>() }.trace(t);
    }
}

/// SAFETY (caller): `data` points at a `T` that is never used again
unsafe fn drop_as<T>(data: *mut u8) {
    // SAFETY: see above
    unsafe { data.cast::<T>().drop_in_place() };
}

const FNV_START: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x100_0000_01b3;

/// What [`Trace::describe`] says of a type: what it looks like, for telling whether the objects in a file are what the program takes them for, and what its edges lead to.
pub struct Description {
    hash: u64,
    edges: Vec<&'static TypeInfo>,
}

impl Description {
    fn bytes(&mut self, bytes: &[u8]) {
        for &b in bytes {
            self.hash = (self.hash ^ u64::from(b)).wrapping_mul(FNV_PRIME);
        }
    }

    /// Its definition, in any form that changes when the definition does.
    pub fn text(&mut self, text: &str) {
        self.bytes(&text.len().to_ne_bytes());
        self.bytes(text.as_bytes());
    }

    /// It has a `T` in it.
    pub fn field<T: Trace>(&mut self) {
        self.text(type_name::<T>());
        T::describe(self);
    }

    /// It has an edge to a `T`.
    pub fn edge<T: Trace>(&mut self) {
        self.edges.push(TypeInfo::of::<T>());
    }
}

/// Types a program knows, for [`Heap::open`](crate::Heap::open). With each come those its edges lead to; only what is behind a [`WordSlot`](crate::WordSlot) or was made something else with
/// [`ScopeLocal::cast`](crate::ScopeLocal::cast) has to be named.
#[cfg(feature = "std")]
#[derive(Default)]
pub struct TypeSet(HashMap<u64, &'static TypeInfo>);

#[cfg(feature = "std")]
impl TypeSet {
    #[must_use]
    pub fn with<T: Trace>(mut self) -> Self {
        let mut found = alloc::vec![TypeInfo::of::<T>()];
        while let Some(info) = found.pop() {
            let d = info.description();
            if self.0.insert(d.hash, info).is_none() {
                found.extend(d.edges);
            }
        }
        self
    }

    #[cfg(all(filed, not(miri)))]
    pub fn find(&self, key: u64) -> Option<&'static TypeInfo> {
        self.0.get(&key).copied()
    }
}

/// Types one heap can hold (a power of two)
const CAP: usize = 1 << 13;
/// Spreads the addresses of type descriptions over the table (Fibonacci hashing)
const SPREAD: u64 = 0x9e37_79b9_7f4a_7c15;

/// The table: open addressing by the address of the description; the place of an entry is the type's number, so finding the number of a type and the type of a number are both one look.
/// Entries are only added, by one atomic write.
pub struct Types(Box<[AtomicPtr<TypeInfo>]>);

impl Default for Types {
    fn default() -> Self {
        // Zeroed by the system: a heap with few types touches few pages of it
        // SAFETY: all zeros is a null AtomicPtr
        Self(unsafe { Box::new_zeroed_slice(CAP).assume_init() })
    }
}

impl Types {
    /// The number of `info`, which gets one the first time.
    #[inline]
    pub fn number(&self, info: &'static TypeInfo) -> u32 {
        let new = core::ptr::from_ref(info).cast_mut();
        #[expect(clippy::cast_possible_truncation, reason = "the high bits, fewer than those of CAP")]
        let first = ((new.addr() as u64).wrapping_mul(SPREAD) >> (u64::BITS - CAP.trailing_zeros())) as usize;
        for i in (first..CAP).chain(0..first) {
            let mut at = self.0[i].load(Ordering::Acquire);
            if at.is_null() {
                at = self.0[i].compare_exchange(null_mut(), new, Ordering::AcqRel, Ordering::Acquire).map_or_else(|other| other, |_| new);
            }
            if core::ptr::eq(at, new) {
                #[expect(clippy::cast_possible_truncation, reason = "below CAP")]
                return i as u32;
            }
        }
        panic!("a heap holds objects of at most {CAP} types");
    }

    /// Give `info` the number `n`; false when there is no such number.
    #[cfg(all(filed, not(miri)))]
    pub fn place(&self, n: usize, info: &'static TypeInfo) -> bool {
        self.0.get(n).is_some_and(|at| {
            at.store(core::ptr::from_ref(info).cast_mut(), Ordering::Release);
            true
        })
    }

    /// The type with number `n`, which an object of this heap has.
    #[inline]
    pub fn info(&self, n: u32) -> &'static TypeInfo {
        let info = self.0[n as usize].load(Ordering::Acquire);
        debug_assert!(!info.is_null(), "objects have numbers given by this table");
        // SAFETY: only `number` writes entries, from `&'static`
        unsafe { &*info }
    }
}
