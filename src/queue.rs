//! The queues work is handed around in: crossbeam's work-stealing ones with `std`, and without it, where one thread collects and nobody steals, a shared queue and a plain stack under the same names.
#[cfg(feature = "std")]
pub use crossbeam_deque::{Injector, Steal, Stealer, Worker};
// A dependency cannot be there only when a feature is not
#[cfg(feature = "std")]
use crossbeam_queue as _;

#[cfg(not(feature = "std"))]
pub use plain::{Injector, Steal, Stealer, Worker};

#[cfg(not(feature = "std"))]
mod plain {
    use alloc::vec::Vec;
    use core::cell::RefCell;
    use core::marker::PhantomData;

    use crossbeam_queue::SegQueue;

    pub enum Steal<T> {
        Empty,
        Success(T),
        #[expect(dead_code, reason = "these queues never ask for another try")]
        Retry,
    }

    impl<T> From<Option<T>> for Steal<T> {
        fn from(found: Option<T>) -> Self {
            found.map_or(Self::Empty, Self::Success)
        }
    }

    impl<T> FromIterator<Self> for Steal<T> {
        fn from_iter<I: IntoIterator<Item = Self>>(iter: I) -> Self {
            iter.into_iter().find(|s| matches!(s, Self::Success(_))).unwrap_or(Self::Empty)
        }
    }

    /// What any thread puts in and takes out.
    pub struct Injector<T>(SegQueue<T>);

    impl<T> Default for Injector<T> {
        fn default() -> Self {
            Self::new()
        }
    }

    impl<T> Injector<T> {
        pub fn new() -> Self {
            Self(SegQueue::new())
        }

        pub fn push(&self, value: T) {
            self.0.push(value);
        }

        pub fn steal(&self) -> Steal<T> {
            self.0.pop().into()
        }

        pub fn steal_batch_and_pop(&self, _: &Worker<T>) -> Steal<T> {
            self.steal()
        }

        pub fn is_empty(&self) -> bool {
            self.0.is_empty()
        }
    }

    /// The work of one thread, last in first out.
    pub struct Worker<T>(RefCell<Vec<T>>);

    impl<T> Worker<T> {
        pub fn new_lifo() -> Self {
            Self(RefCell::default())
        }

        pub fn push(&self, value: T) {
            self.0.borrow_mut().push(value);
        }

        pub fn pop(&self) -> Option<T> {
            self.0.borrow_mut().pop()
        }

        #[expect(clippy::unused_self, reason = "there are no thieves")]
        pub fn stealer(&self) -> Stealer<T> {
            Stealer(PhantomData)
        }
    }

    /// For thieves, of which there are none: whoever owns the work does all of it.
    pub struct Stealer<T>(PhantomData<fn() -> T>);

    impl<T> Stealer<T> {
        #[expect(clippy::unused_self, reason = "there is nothing to steal")]
        pub fn steal_batch_and_pop(&self, _: &Worker<T>) -> Steal<T> {
            Steal::Empty
        }
    }
}
