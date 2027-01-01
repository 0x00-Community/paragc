#![doc = include_str!("../README.md")]
#![no_std]
extern crate alloc;
#[cfg(feature = "std")]
extern crate std;

extern crate self as paragc;

#[cfg(not(feature = "std"))]
mod alone;
mod bump;
#[cfg(feature = "std")]
mod growth;
mod handle;
mod heap;
mod layout;
mod mark;
mod pages;
mod queue;
#[cfg(all(filed, not(miri)))]
mod segment;
#[cfg(all(mapped, windows, not(miri)))]
#[path = "segment_windows.rs"]
mod segment;
#[cfg(feature = "std")]
mod snapshot;
mod storageunit;
mod sweep;
mod sync;
#[cfg(feature = "std")]
mod threads;
mod types;

pub use handle::{Brand, Fat, Handle, HandleSlot, RAW_TAG, ScopeGlobal, ScopeLocal, Slot, WORD_PAYLOAD, WORD_POINTER_MIN, Weak, WordSlot, word_pointer};
pub use heap::{AllocError, CollectionKind, Heap, Scope, Stats, Tlab, YoungEvacuation};
pub use layout::MAX_OBJECT;
pub use mark::{Ephemerons, Trace, Tracer, WeakEdge};
pub use paragc_macros::Trace;
#[cfg(all(mapped, not(miri)))]
pub use segment::Segment;
#[cfg(feature = "std")]
pub use snapshot::{Snapshot, SnapshotObject};
pub use storageunit::{BYTES_PER_SU, ExternalCharge, SuEdge, SuEvent, SuMeasure, SuTrigger, SuUsage};
pub use types::Description;
#[cfg(feature = "std")]
pub use types::TypeSet;
