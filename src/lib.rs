#![doc = include_str!("../README.md")]
extern crate self as paragc;

mod handle;
mod heap;
mod layout;
mod mark;
mod pages;
#[cfg(all(mapped, not(miri)))]
mod segment;
mod snapshot;
mod storageunit;
mod sweep;
mod sync;
mod types;

pub use handle::{Brand, Far, Handle, HandleSlot, RAW_TAG, ScopeGlobal, ScopeLocal, Slot, WORD_PAYLOAD, WORD_POINTER_MIN, Weak, WeakId, WordSlot, word_pointer};
pub use heap::{AllocError, CollectionKind, GroupMember, Heap, Scope, Stats, Tlab, YoungEvacuation};
pub use layout::MAX_OBJECT;
pub use mark::{Ephemerons, Trace, Tracer, WeakEdge};
pub use paragc_macros::Trace;
#[cfg(all(mapped, not(miri)))]
pub use segment::{Segment, SegmentSpace};
pub use snapshot::{Snapshot, SnapshotObject};
pub use storageunit::{BYTES_PER_SU, ExternalCharge, SuEdge, SuEvent, SuMeasure, SuTrigger, SuUsage};
