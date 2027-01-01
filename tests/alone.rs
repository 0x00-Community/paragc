//! Without `std` a panic in a collection cannot be caught, and a heap left half swept must not be used: the program ends there. The other tests run without `std` as well
//! (`cargo test --no-default-features --tests`), where the calling thread collects alone.
#![cfg(not(feature = "std"))]
use std::num::NonZeroUsize;
use std::process::Command;

use paragc::{Heap, Trace, Tracer};

/// Set in the process that is to end
const CHILD: &str = "PARAGC_TEST_CHILD";

struct Fuse {
    lit: bool,
}

impl Drop for Fuse {
    fn drop(&mut self) {
        assert!(!self.lit, "the fuse blew");
    }
}

// SAFETY: no pointers
unsafe impl Trace for Fuse {
    const NO_EDGES: bool = true;
    fn trace(&self, _: &mut Tracer<'_>) {}
}

/// A collection that finds one dead `Fuse`; then the program says it went on, even when the panic was caught.
fn collect_one(lit: bool) {
    let caught = std::panic::catch_unwind(|| {
        Heap::numbered(NonZeroUsize::MIN, 1, |mut heap| {
            heap.scope(|s| _ = s.alloc(Fuse { lit }));
            heap.collect();
            heap.collect();
        });
    });
    println!("went on, caught {}", caught.is_err());
}

fn child(test: &str, lit: bool) -> Option<(bool, String)> {
    if std::env::var_os(CHILD).is_some() {
        collect_one(lit);
        return None;
    }
    let out = Command::new(std::env::current_exe().expect("this test")).args(["--exact", test, "--nocapture"]).env(CHILD, "1").output().expect("it runs");
    Some((out.status.success(), String::from_utf8_lossy(&out.stdout).into_owned()))
}

#[test]
fn a_destructor_that_panics_ends_the_program() {
    if let Some((success, out)) = child("a_destructor_that_panics_ends_the_program", true) {
        assert!(!success && !out.contains("went on"), "{out}");
    }
}

#[test]
fn one_that_does_not_lets_it_go_on() {
    if let Some((success, out)) = child("one_that_does_not_lets_it_go_on", false) {
        assert!(success && out.contains("went on, caught false"), "{out}");
    }
}
