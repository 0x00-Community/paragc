//! The types of the objects in a heap: headers hold a number, and this table, one per heap, says what to do with an object of that number in this process.
//!
//! A number means the same wherever the heap's memory is read; the functions behind it are at other addresses in every process.
use core::any::type_name;
use core::marker::PhantomData;
use core::mem::needs_drop;
use core::ptr::null_mut;
use core::sync::atomic::{AtomicPtr, Ordering};

use crate::Trace;
use crate::mark::{Tracer, TracerInternal};

/// What this process knows about a type.
pub struct TypeInfo {
    /// Visits the edges in the object's data: tracing (read only) or relocating (exclusive rewrite), depending on the Tracer's mode
    pub visit: unsafe fn(*mut u8, &mut Tracer<'_>),
    /// Finalizes the object's data; None when the type needs no destructor
    pub drop: Option<unsafe fn(*mut u8)>,
    pub name: fn() -> &'static str,
}

struct InfoOf<T>(PhantomData<T>);

impl<T: Trace> InfoOf<T> {
    const INFO: TypeInfo = TypeInfo { visit: visit_as::<T>, drop: if needs_drop::<T>() { Some(drop_as::<T>) } else { None }, name: type_name::<T> };
}

impl TypeInfo {
    pub fn of<T: Trace>() -> &'static Self {
        &InfoOf::<T>::INFO
    }
}

/// SAFETY (caller): `data` points at a live `T`; in relocating mode the caller holds it exclusively (no mutators, no other collector thread touches its data)
unsafe fn visit_as<T: Trace>(data: *mut u8, t: &mut Tracer<'_>) {
    #[cfg(debug_assertions)]
    if t.asks_leaf::<T>() {
        return;
    }
    t.is_a::<T>();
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

    /// The type with number `n`, which an object of this heap has.
    #[inline]
    pub fn info(&self, n: u32) -> &'static TypeInfo {
        let info = self.0[n as usize].load(Ordering::Acquire);
        debug_assert!(!info.is_null(), "objects have numbers given by this table");
        // SAFETY: only `number` writes entries, from `&'static`
        unsafe { &*info }
    }
}
