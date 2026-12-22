//! [`Bell`]: who waits is woken, and who is not ready does not keep the one who rings.
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use super::Bell;

const WAITERS: usize = 8;
const RINGS: usize = if cfg!(miri) { 20 } else { 2_000 };
/// How often a waiter looks before it sleeps the first time, and more
const AT_FIRST: usize = 100;

/// All wait at one door that somebody rings at again and again before it opens. Woken once per ring, each looks twice: when it wakes and before it sleeps.
#[test]
fn a_ring_wakes_those_who_wait_once() {
    let (bell, open, looks, asleep) = (Bell::default(), AtomicBool::new(false), AtomicUsize::new(0), AtomicUsize::new(0));
    thread::scope(|s| {
        for _ in 0..WAITERS {
            s.spawn(|| {
                asleep.fetch_add(1, Ordering::AcqRel);
                bell.wait(|| {
                    looks.fetch_add(1, Ordering::Relaxed);
                    open.load(Ordering::Acquire)
                });
            });
        }
        while asleep.load(Ordering::Acquire) < WAITERS {
            thread::yield_now();
        }
        for _ in 0..RINGS {
            bell.ring();
            thread::yield_now();
        }
        let seen = looks.load(Ordering::Relaxed);
        open.store(true, Ordering::Release);
        bell.ring();
        assert!(seen <= WAITERS * (AT_FIRST + 2 * RINGS), "{seen} looks for {RINGS} rings");
    });
}

/// Every change wakes whoever waits for it, also one that comes between the look and the sleep.
#[test]
fn no_ring_is_missed() {
    let (bell, turn) = (Bell::default(), AtomicUsize::new(0));
    let started = Instant::now();
    thread::scope(|s| {
        for me in 0..WAITERS {
            let (bell, turn) = (&bell, &turn);
            s.spawn(move || {
                for round in 0..RINGS / 10 {
                    bell.wait(|| turn.load(Ordering::Acquire) == round * WAITERS + me);
                    turn.fetch_add(1, Ordering::AcqRel);
                    bell.ring();
                }
            });
        }
    });
    assert_eq!(turn.into_inner(), RINGS / 10 * WAITERS);
    assert!(started.elapsed() < Duration::from_secs(600));
}
