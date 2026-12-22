#![doc = include_str!("../README.md")]
extern crate self as paragc;

mod handle;
mod heap;
mod layout;
mod mark;
#[cfg(crossheap)]
mod shm;
mod snapshot;
mod storageunit;
mod sweep;
mod sync;

pub use handle::{Brand, Far, Handle, HandleSlot, RAW_TAG, ScopeGlobal, ScopeLocal, Slot, WORD_PAYLOAD, WORD_POINTER_MIN, Weak, WeakId, WordSlot, word_pointer};
#[cfg(crossheap)]
pub use handle::{CrossHeapBrand, CrossHeapGlobal, CrossHeapLocal, CrossHeapRef, CrossHeapSlot, CrossHeapWeak, EdgeMap, SIGNATURE_BYTES, Shared, Signature};
pub use heap::{AllocError, CollectionKind, GroupMember, Heap, Scope, Stats, Tlab, YoungEvacuation};
#[cfg(crossheap)]
pub use heap::{CrossHeap, CrossHeapScope, CrossHeapStats, HeapDead};
pub use layout::MAX_OBJECT;
pub use mark::{Ephemerons, Trace, Tracer, WeakEdge};
pub use paragc_macros::{Shared, Trace};
#[cfg(crossheap)]
pub use shm::CrossHeapSpace;
pub use snapshot::{Snapshot, SnapshotObject};
pub use storageunit::{BYTES_PER_SU, ExternalCharge, SuEdge, SuEvent, SuMeasure, SuTrigger, SuUsage};
