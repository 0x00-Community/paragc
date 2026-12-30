//! [`SegVec::turn`]: each use of an element has a number of its own.
use super::{Ordering, SegVec};

#[test]
fn a_turn_never_comes_again() {
    let cells = SegVec::<u8>::default();
    assert_eq!((cells.turn(0), cells.renew(0)), (0, false), "nothing there");
    let i = cells.push(7);
    assert_eq!(cells.turn(i), 1);
    assert!(cells.renew(i));
    assert_eq!((cells.turn(i), cells.get(i)), (2, Some(&7)));
    // The last one is not used, and stays
    cells.cell(i).unwrap().turn.store(u32::MAX - 1, Ordering::Relaxed);
    for _ in 0..2 {
        assert!(!cells.renew(i));
        assert_eq!(cells.turn(i), u32::MAX);
    }
}
