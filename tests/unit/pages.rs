//! The bitmap of blocks and the runs taken from it.
use alloc::vec::Vec;
use std::collections::BTreeSet;
use std::sync::atomic::Ordering;

use super::{BLOCK, CHUNK, PER_WORD, Pages, RESERVED, Used};

#[test]
fn runs_are_found_where_enough_ones_are_adjacent() {
    assert_eq!(Used::run(0b0110_1110, 1), Some(1));
    assert_eq!(Used::run(0b0110_1110, 3), Some(1));
    assert_eq!(Used::run(0b0110_0110, 3), None);
    assert_eq!(Used::run(u64::MAX, 64), Some(0));
    assert_eq!(Used::run(u64::MAX << 1, 64), None);
    assert_eq!(Used::run(u64::MAX << 1, 63), Some(1));
    assert_eq!(Used::run(0, 1), None);
    for n in 1..=PER_WORD {
        for at in 0..=PER_WORD - n {
            assert_eq!(Used::run(Used::mask(n) << at, n), Some(u32::try_from(at).unwrap()));
        }
    }
}

fn taken(pages: &Pages) -> u32 {
    pages.used.0.iter().map(|w| w.load(Ordering::Relaxed).count_ones()).sum()
}

#[test]
fn freed_runs_are_used_again() {
    let pages = Pages::anonymous(0);
    let sizes = [1, 2, 63, 64, 65, 200, 3];
    let mut places = Vec::new();
    for round in 0..3 {
        let runs: Vec<_> = sizes.iter().map(|&n| (pages.take_run(n * BLOCK - 7).unwrap(), n)).collect();
        for &(p, n) in &runs {
            assert_eq!(p.addr().get() % BLOCK, 0);
            // SAFETY: just taken
            unsafe { p.write_bytes(round, n * BLOCK) };
        }
        assert_eq!(taken(&pages) as usize, sizes.iter().sum::<usize>() + RESERVED.count_ones() as usize);
        let mut at: Vec<_> = runs.iter().map(|&(p, n)| (p.addr().get(), n)).collect();
        at.sort_unstable();
        assert!(at.windows(2).all(|w| w[0].0 + w[0].1 * BLOCK <= w[1].0), "runs do not overlap");
        places.push(at);
        for (p, n) in runs {
            // SAFETY: as taken, not used again
            unsafe { pages.give_run(p, n * BLOCK - 7) };
        }
        assert_eq!(taken(&pages), RESERVED.count_ones());
    }
    assert_eq!(places[1], places[2], "nothing is lost between rounds");
}

#[test]
fn threads_never_get_the_same_block() {
    const THREADS: usize = 8;
    const EACH: usize = 400;
    let pages = Pages::anonymous(0);
    let all: Vec<Vec<(usize, usize)>> = std::thread::scope(|s| {
        let work = |t: usize| {
            let pages = &pages;
            move || {
                let mut kept = Vec::new();
                for i in 0..EACH {
                    let n = [1, 3, 64, 7, 100][(t + i) % 5];
                    let p = if n == 1 { pages.take() } else { pages.take_run(n * BLOCK).unwrap() };
                    // SAFETY: just taken: whoever else had it would see its mark overwritten
                    unsafe { p.cast::<usize>().write(t * EACH + i) };
                    if i % 2 == 0 {
                        kept.push((p, n, t * EACH + i));
                    } else if n == 1 {
                        // SAFETY: not used again
                        unsafe { pages.give(p) };
                    } else {
                        // SAFETY: as above
                        unsafe { pages.give_run(p, n * BLOCK) };
                    }
                }
                // SAFETY: still ours
                assert!(kept.iter().all(|&(p, _, mark)| unsafe { p.cast::<usize>().read() } == mark));
                kept.into_iter().map(|(p, n, _)| (p.addr().get() / BLOCK, n)).collect()
            }
        };
        let threads: Vec<_> = (0..THREADS).map(|t| s.spawn(work(t))).collect();
        threads.into_iter().map(|t| t.join().unwrap()).collect()
    });
    let mut blocks = BTreeSet::new();
    for (first, n) in all.into_iter().flatten() {
        assert!((first..first + n).all(|b| blocks.insert(b)), "taken twice");
    }
}

/// With no whole chunk left single blocks are handed out, and only those that are free: not the rest of the word they are in.
#[test]
fn the_last_blocks_are_not_handed_out_twice() {
    let pages = Pages::anonymous(0);
    let words = pages.memory.size() / CHUNK;
    // Everything but the first block of the last word
    let last = (words - 1) * PER_WORD;
    for word in &pages.used.0[..words] {
        word.store(u64::MAX, Ordering::Relaxed);
    }
    pages.used.0[words - 1].store(u64::MAX << 1, Ordering::Relaxed);
    pages.memory.commit(last * BLOCK, CHUNK).unwrap();
    pages.grown.store(words, Ordering::Relaxed);
    assert_eq!(pages.take_block(), Some(pages.block(last)));
    assert_eq!(pages.take_block(), None, "the others are in use");
}

#[test]
fn a_run_longer_than_the_stretch_is_refused() {
    let pages = Pages::anonymous(0);
    assert!(pages.take_run(pages.memory.size() + 1).is_none());
    assert!(pages.take_run(pages.memory.size()).is_none(), "the start is reserved");
    assert_eq!(pages.grown.load(Ordering::Relaxed), 0, "nothing was taken for it");
    assert!(pages.take_run(2 * CHUNK).is_some());
}
