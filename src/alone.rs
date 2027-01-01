//! What [`crate::sync`] has of threads and panics without `std`: the caller does all the work of a collection.
//!
//! Mutators may still be on many threads, which the host started; whoever waits for another one looks again and again.
use alloc::vec;
use alloc::vec::Vec;
use core::marker::PhantomData;
use core::num::NonZeroUsize;

use crossbeam_utils::Backoff;

/// No threads but the caller's.
pub struct Pool(());

impl Pool {
    pub fn new(_: NonZeroUsize) -> Self {
        Self(())
    }

    #[expect(clippy::unused_self, reason = "as the pool of threads has it")]
    pub fn team(&self, _: usize) -> Team<'_> {
        Team(PhantomData)
    }

    pub fn settled(self) -> Self {
        self
    }
}

pub struct Team<'p>(PhantomData<(&'p Pool, core::cell::Cell<()>)>);

/// The pool's has something to give back.
impl Drop for Team<'_> {
    fn drop(&mut self) {}
}

impl Team<'_> {
    #[expect(clippy::unused_self, reason = "as the pool of threads has it")]
    pub fn len(&self) -> usize {
        1
    }

    #[expect(clippy::unused_self, reason = "as the pool of threads has it")]
    pub fn run<R: Send>(&self, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
        vec![f(0)]
    }
}

/// Where threads wait for what others bring about.
#[derive(Default)]
pub struct Bell(());

impl Bell {
    #[expect(clippy::unused_self, reason = "nobody sleeps here")]
    pub fn wait(&self, ready: impl Fn() -> bool) {
        let backoff = Backoff::new();
        while !ready() {
            backoff.snooze();
        }
    }

    #[expect(clippy::unused_self, reason = "nobody sleeps here")]
    pub fn ring(&self) {}
}

/// Ends the program when a panic passes: it cannot be caught without `std`, and would leave the heap half done.
struct Whole;

impl Whole {
    fn keep<R>(work: impl FnOnce() -> R) -> R {
        let whole = Self;
        let done = work();
        core::mem::forget(whole);
        done
    }
}

impl Drop for Whole {
    fn drop(&mut self) {
        // A panic while another one unwinds aborts
        panic!("a panic in a collection, which cannot go on without `std`");
    }
}

/// Where the panics of destructors would go; here they end the program.
#[derive(Default)]
pub struct Panics(());

impl Panics {
    #[expect(clippy::unused_self, reason = "nothing is kept")]
    pub fn through<R>(&self, work: impl FnMut() -> R) -> R {
        Whole::keep(work)
    }

    #[expect(clippy::unused_self, reason = "nothing is kept")]
    pub fn raise(&self) {}

    #[expect(clippy::unused_self, reason = "nothing is kept")]
    pub fn raise_at_end(&self) {}
}

/// Does `work`, then `after`.
pub fn and_then<S: ?Sized, R>(state: &mut S, work: impl FnOnce(&mut S) -> R, after: impl FnOnce(&mut S)) -> R {
    let done = Whole::keep(|| work(state));
    after(state);
    done
}
